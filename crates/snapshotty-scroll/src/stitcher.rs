use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use image::RgbaImage;

use crate::edge_dimming::{LumaPlane, ScrollingCaptureEdgeDimmingDetector};
use crate::offset_verifier::{Plan, ScrollingCaptureOffsetVerifier, Verdict, fits_any_expectation};
use crate::sticky_edges::{ScrollingCaptureStickyEdges, StaticSides, StickyEdges};
use crate::types::{
    MergeDirection, StitchAlignmentDebugInfo, StitchAlignmentPath, StitchOutcome, StitchSafety,
    StitchUpdate,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchSearchMode {
    Guided,
    Recovery,
}

#[derive(Debug, Clone)]
struct RasterImage {
    width: usize,
    height: usize,
    bytes_per_row: usize,
    pixels: Vec<u8>,
}

impl RasterImage {
    fn from_rgba_image(image: &RgbaImage) -> Option<Self> {
        let width = image.width() as usize;
        let height = image.height() as usize;
        if width == 0 || height == 0 {
            return None;
        }
        let bytes_per_row = width * 4;
        Some(Self {
            width,
            height,
            bytes_per_row,
            pixels: image.as_raw().clone(),
        })
    }

    /// Copies `row_count` rows starting at `start_row` so committed slices do not
    /// retain the full source frame in memory.
    fn rows(&self, start_row: usize, row_count: usize) -> Self {
        let start = start_row * self.bytes_per_row;
        let end = start + row_count * self.bytes_per_row;
        Self {
            width: self.width,
            height: row_count,
            bytes_per_row: self.bytes_per_row,
            pixels: self.pixels[start..end].to_vec(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn block_difference(
        &self,
        other: &Self,
        start_row: usize,
        other_start_row: usize,
        row_count: usize,
        x_start: usize,
        x_end: usize,
        column_stride: usize,
        row_stride: usize,
    ) -> f64 {
        if row_count == 0
            || start_row + row_count > self.height
            || other_start_row + row_count > other.height
        {
            return 255.0;
        }
        let safe_end = self.width.min(other.width).min(x_end);
        if x_start >= safe_end {
            return 255.0;
        }
        let safe_col_stride = column_stride.max(1);
        let safe_row_stride = row_stride.max(1);
        let mut total = 0.0f64;
        let mut count = 0usize;

        let mut row_offset = 0usize;
        while row_offset < row_count {
            let lhs_row = (start_row + row_offset) * self.bytes_per_row;
            let rhs_row = (other_start_row + row_offset) * other.bytes_per_row;
            let mut x = x_start;
            while x < safe_end {
                let lhs_idx = lhs_row + x * 4;
                let rhs_idx = rhs_row + x * 4;
                total += self.color_difference(other, lhs_idx, rhs_idx);
                count += 1;
                x += safe_col_stride;
            }
            row_offset += safe_row_stride;
        }

        if count > 0 {
            total / (count as f64)
        } else {
            255.0
        }
    }

    #[inline]
    fn color_difference(&self, other: &Self, lhs_idx: usize, rhs_idx: usize) -> f64 {
        let lr = i32::from(self.pixels[lhs_idx]);
        let lg = i32::from(self.pixels[lhs_idx + 1]);
        let lb = i32::from(self.pixels[lhs_idx + 2]);

        let rr = i32::from(other.pixels[rhs_idx]);
        let rg = i32::from(other.pixels[rhs_idx + 1]);
        let rb = i32::from(other.pixels[rhs_idx + 2]);

        let dr = (lr - rr).abs();
        let dg = (lg - rg).abs();
        let db = (lb - rb).abs();

        let lhs_luma = lr * 299 + lg * 587 + lb * 114;
        let rhs_luma = rr * 299 + rg * 587 + rb * 114;

        let color_avg = f64::from(dr + dg + db) / 3.0;
        let luma_diff = f64::from((lhs_luma - rhs_luma).abs()) / 1000.0;
        color_avg * 0.42 + luma_diff * 0.58
    }

    fn copy_rows_into(&self, start_row: usize, row_count: usize, dest: &mut [u8], dest_row: usize) {
        if row_count == 0 {
            return;
        }
        let src_start = start_row * self.bytes_per_row;
        let byte_len = row_count * self.bytes_per_row;
        let dst_start = dest_row * self.bytes_per_row;
        dest[dst_start..dst_start + byte_len]
            .copy_from_slice(&self.pixels[src_start..src_start + byte_len]);
    }

    fn make_rgba_image(&self) -> Option<RgbaImage> {
        RgbaImage::from_raw(self.width as u32, self.height as u32, self.pixels.clone())
    }

    fn make_luma_plane(&self) -> LumaPlane {
        LumaPlane::from_rgba(&self.pixels, self.width, self.height, self.bytes_per_row)
    }
}

/// Slice of accepted rows stored without retaining the full source frame.
#[derive(Debug, Clone)]
pub struct ContentSlice {
    raster: RasterImage,
    start_row: usize,
    row_count: usize,
}

impl ContentSlice {
    pub fn start_row(&self) -> usize {
        self.start_row
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }
}

#[derive(Debug, Clone)]
struct Match {
    direction: MergeDirection,
    delta_y: usize,
    pixel_score: f64,
    total_score: f64,
    strong_band_count: usize,
    band_count: usize,
    worst_band_score: f64,
    band_variance: f64,
    confirmed_by_frames: bool,
    is_blank_overlap: bool,
}

#[derive(Debug, Clone)]
struct MatchSearchResult {
    best: Match,
    runner_up: Option<Match>,
}

#[derive(Debug, Clone, Copy)]
struct OverlapMetrics {
    average_difference: f64,
    strong_band_count: usize,
    band_count: usize,
    worst_difference: f64,
    variance: f64,
}

#[derive(Debug, Clone, Copy)]
struct VisionAlignmentEstimate {
    delta_y: usize,
    agreement_count: usize,
    delta_spread: usize,
}

struct OffsetVerification<'a> {
    plan: Option<Plan<'a>>,
    verdicts: Vec<Option<Verdict>>,
}

impl<'a> OffsetVerification<'a> {
    fn new(plan: Option<Plan<'a>>, max_offset: usize) -> Self {
        Self {
            plan,
            verdicts: vec![None; max_offset + 1],
        }
    }

    fn verdict(&mut self, offset: usize) -> Verdict {
        let Some(plan) = &self.plan else {
            return Verdict::NoEvidence;
        };
        if offset >= self.verdicts.len() {
            return plan.verify(offset);
        }
        if let Some(known) = self.verdicts[offset] {
            return known;
        }
        let v = plan.verify(offset);
        self.verdicts[offset] = Some(v);
        v
    }
}

/// Vertical scrolling stitcher with slice-only memory model, sticky chrome &
/// static sidebar exclusion, bottom-edge fade clearance, fast guided matching,
/// multi-scale normalized cross-correlation recovery, and 1px offset verification.
pub struct ScrollingCaptureStitcher {
    base_raster: Option<RasterImage>,
    last_raster: Option<RasterImage>,
    last_luma: Option<LumaPlane>,
    content_slices: Vec<ContentSlice>,
    sticky: ScrollingCaptureStickyEdges,
    edge_dimming: ScrollingCaptureEdgeDimmingDetector,
    header_height: usize,
    footer_height: usize,
    leading_static_width: usize,
    trailing_static_width: usize,
    merge_direction: MergeDirection,
    cached_merged_image: Option<RgbaImage>,
    last_match: Option<Match>,
    match_not_found_count: u32,
    tail_start_row: Option<usize>,
    consecutive_blank_rows: usize,
    accepted_frame_count: u32,
}

impl Default for ScrollingCaptureStitcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollingCaptureStitcher {
    const MINIMUM_CONFIRMED_DELTA: usize = ScrollingCaptureOffsetVerifier::MINIMUM_CONFIRMED_DELTA;

    pub fn new() -> Self {
        Self {
            base_raster: None,
            last_raster: None,
            last_luma: None,
            content_slices: Vec::new(),
            sticky: ScrollingCaptureStickyEdges::new(),
            edge_dimming: ScrollingCaptureEdgeDimmingDetector::new(),
            header_height: 0,
            footer_height: 0,
            leading_static_width: 0,
            trailing_static_width: 0,
            merge_direction: MergeDirection::Unresolved,
            cached_merged_image: None,
            last_match: None,
            match_not_found_count: 0,
            tail_start_row: None,
            consecutive_blank_rows: 0,
            accepted_frame_count: 0,
        }
    }

    pub fn accepted_frame_count(&self) -> u32 {
        self.accepted_frame_count
    }

    pub fn content_slice_count(&self) -> usize {
        self.content_slices.len()
    }

    pub fn sticky_edges(&self) -> StickyEdges {
        StickyEdges::new(self.header_height, self.footer_height)
    }

    pub fn static_sides(&self) -> StaticSides {
        StaticSides::new(self.leading_static_width, self.trailing_static_width)
    }

    pub fn measured_dimmed_depth(&self) -> Option<usize> {
        self.edge_dimming.measured_dimmed_depth()
    }

    pub fn edge_clearance(&self) -> usize {
        let Some(base) = &self.base_raster else {
            return 0;
        };
        let usable = base
            .height
            .saturating_sub(self.header_height + self.footer_height);
        self.edge_dimming.edge_clearance(usable)
    }

    pub fn last_accepted_image(&self) -> Option<RgbaImage> {
        self.last_raster.as_ref().and_then(|r| r.make_rgba_image())
    }

    pub fn output_height(&self) -> u32 {
        self.rendered_slices()
            .iter()
            .map(|s| s.row_count as u32)
            .sum()
    }

    fn tail_row_count(&self) -> usize {
        match (self.tail_start_row, &self.last_raster) {
            (Some(tail_start), Some(last)) => {
                let content_bottom = last.height.saturating_sub(self.footer_height);
                content_bottom.saturating_sub(tail_start)
            }
            _ => 0,
        }
    }

    /// Initializes the stitcher with the first captured frame.
    pub fn start(&mut self, image: &RgbaImage) -> Option<StitchUpdate> {
        let raster = RasterImage::from_rgba_image(image)?;
        let height = raster.height;

        self.base_raster = Some(raster.clone());
        self.last_raster = Some(raster.clone());
        self.last_luma = None;
        self.content_slices = vec![ContentSlice {
            raster,
            start_row: 0,
            row_count: height,
        }];
        self.sticky.reset();
        self.edge_dimming = ScrollingCaptureEdgeDimmingDetector::new();
        self.header_height = 0;
        self.footer_height = 0;
        self.leading_static_width = 0;
        self.trailing_static_width = 0;
        self.merge_direction = MergeDirection::Unresolved;
        self.cached_merged_image = Some(image.clone());
        self.last_match = None;
        self.match_not_found_count = 0;
        self.tail_start_row = None;
        self.consecutive_blank_rows = 0;
        self.accepted_frame_count = 1;

        Some(StitchUpdate {
            outcome: StitchOutcome::Initialized,
            merged_image: Some(image.clone()),
            accepted_frame_count: self.accepted_frame_count,
            output_height: self.output_height(),
            match_failure_count: self.match_not_found_count,
            merge_direction: self.merge_direction,
            likely_reached_boundary: false,
            safety: StitchSafety::Confirmed,
            alignment_debug: Some(StitchAlignmentDebugInfo {
                path: StitchAlignmentPath::InitialFrame,
                used_vision_estimate: false,
                confidence: 1.0,
                pixel_score: None,
                total_score: None,
                append_delta_y: None,
                vision_agreement_count: 0,
            }),
        })
    }

    /// Appends a subsequent frame to the stitcher, clamping output at `max_output_height`.
    pub fn append(
        &mut self,
        image: &RgbaImage,
        max_output_height: u32,
        expected_signed_delta_pixels: Option<i32>,
        render_merged_image: bool,
        allows_settled_partial_step: bool,
        requires_expected_travel: bool,
    ) -> Option<StitchUpdate> {
        let (last_raster, base_raster) = match (self.last_raster.clone(), self.base_raster.clone())
        {
            (Some(l), Some(b)) => (l, b),
            _ => return self.start(image),
        };
        let raster = RasterImage::from_rgba_image(image)?;
        let expected_delta_pixels = expected_signed_delta_pixels.map(|v| v.unsigned_abs() as usize);

        if raster.width != last_raster.width || raster.height != last_raster.height {
            self.match_not_found_count += 1;
            return Some(self.current_update(
                StitchOutcome::IgnoredAlignmentFailed,
                render_merged_image,
                false,
                None,
                None,
            ));
        }

        let previous_luma = self
            .last_luma
            .take()
            .unwrap_or_else(|| last_raster.make_luma_plane());
        let current_luma = raster.make_luma_plane();

        let inferred_sides = self.sticky.infer_pair_sides(&previous_luma, &current_luma);
        let inferred_leading = self.leading_static_width.max(inferred_sides.leading);
        let inferred_trailing = self.trailing_static_width.max(inferred_sides.trailing);
        let inferred_header = self.header_height;
        let inferred_footer = self.footer_height;

        let vision_alignment_estimate = self.estimate_ncc_alignment(
            &previous_luma,
            &current_luma,
            inferred_header,
            inferred_footer,
            inferred_leading,
            inferred_trailing,
        );

        let matching_expected_delta: Option<i32> = if allows_settled_partial_step {
            if let (Some(exp), Some(est)) = (expected_delta_pixels, vision_alignment_estimate) {
                if est.agreement_count >= 2 && est.delta_y > 0 && est.delta_y < exp {
                    let sign = if expected_signed_delta_pixels.unwrap_or(0) < 0 {
                        -1
                    } else {
                        1
                    };
                    Some((est.delta_y as i32) * sign)
                } else {
                    expected_signed_delta_pixels
                }
            } else {
                expected_signed_delta_pixels
            }
        } else {
            expected_signed_delta_pixels
        };

        let frame_difference = self.content_difference(
            &last_raster,
            &raster,
            inferred_header,
            inferred_footer,
            inferred_leading,
            inferred_trailing,
        );

        let mut verification = self.make_offset_verification(
            &previous_luma,
            &current_luma,
            inferred_header,
            inferred_footer,
            inferred_leading,
            inferred_trailing,
        );

        let fast_guided_match = self.best_match(
            &last_raster,
            &raster,
            &mut verification,
            requires_expected_travel,
            inferred_header,
            inferred_footer,
            inferred_leading,
            inferred_trailing,
            matching_expected_delta,
            expected_delta_pixels,
            None,
            MatchSearchMode::Guided,
        );

        let strong_vision_movement = has_strong_vision_movement(vision_alignment_estimate);

        if frame_difference < 8.5 && !strong_vision_movement && fast_guided_match.is_none() {
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredNoMovement {
                    likely_reached_boundary: true,
                },
                render_merged_image,
                true,
                None,
                Some(StitchAlignmentDebugInfo {
                    path: StitchAlignmentPath::DuplicateBoundary,
                    used_vision_estimate: vision_alignment_estimate.is_some(),
                    confidence: 1.0,
                    pixel_score: None,
                    total_score: None,
                    append_delta_y: None,
                    vision_agreement_count: 0,
                }),
            ));
        }

        let mut alignment_path = StitchAlignmentPath::FastGuided;
        let mut chosen_match = fast_guided_match.clone();

        if self.should_validate_fast_guided_match(&chosen_match, vision_alignment_estimate) {
            let guided_vision_match = self.best_match(
                &last_raster,
                &raster,
                &mut verification,
                requires_expected_travel,
                inferred_header,
                inferred_footer,
                inferred_leading,
                inferred_trailing,
                matching_expected_delta,
                expected_delta_pixels,
                vision_alignment_estimate,
                MatchSearchMode::Guided,
            );

            if let Some(gv) = guided_vision_match {
                chosen_match = Some(gv);
                alignment_path = StitchAlignmentPath::GuidedVision;
            } else if chosen_match.is_none()
                || !fast_guided_match_disagrees_with_vision(
                    chosen_match.as_ref(),
                    vision_alignment_estimate,
                )
            {
                chosen_match = fast_guided_match;
                alignment_path = StitchAlignmentPath::FastGuided;
            } else {
                chosen_match = None;
            }
        }

        if chosen_match.is_none() {
            chosen_match = self.best_match(
                &last_raster,
                &raster,
                &mut verification,
                requires_expected_travel,
                inferred_header,
                inferred_footer,
                inferred_leading,
                inferred_trailing,
                matching_expected_delta,
                expected_delta_pixels,
                vision_alignment_estimate,
                MatchSearchMode::Recovery,
            );
            alignment_path = StitchAlignmentPath::RecoveryVision;
        }

        if let (Some(exp), Some(candidate)) = (expected_delta_pixels, chosen_match.as_ref())
            && exp > 0
            && !candidate.confirmed_by_frames
            && !self.is_verified_settled_partial_match(
                candidate,
                exp,
                vision_alignment_estimate,
                allows_settled_partial_step,
            )
            && self.strongly_contradicts_known_step(candidate, exp, vision_alignment_estimate)
        {
            self.match_not_found_count += 1;
            let debug = StitchAlignmentDebugInfo {
                path: StitchAlignmentPath::AlignmentFailed,
                used_vision_estimate: vision_alignment_estimate.is_some(),
                confidence: matcher_confidence(candidate),
                pixel_score: Some(candidate.pixel_score),
                total_score: Some(candidate.total_score),
                append_delta_y: Some(candidate.delta_y as u32),
                vision_agreement_count: vision_alignment_estimate.map_or(0, |v| v.agreement_count),
            };
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredAlignmentFailed,
                render_merged_image,
                false,
                None,
                Some(debug),
            ));
        }

        if self.is_likely_duplicate_boundary(
            frame_difference,
            chosen_match.as_ref(),
            expected_delta_pixels,
            vision_alignment_estimate,
        ) {
            let debug = StitchAlignmentDebugInfo {
                path: StitchAlignmentPath::DuplicateBoundary,
                used_vision_estimate: vision_alignment_estimate.is_some(),
                confidence: chosen_match.as_ref().map_or(1.0, matcher_confidence),
                pixel_score: chosen_match.as_ref().map(|m| m.pixel_score),
                total_score: chosen_match.as_ref().map(|m| m.total_score),
                append_delta_y: None,
                vision_agreement_count: vision_alignment_estimate.map_or(0, |v| v.agreement_count),
            };
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredNoMovement {
                    likely_reached_boundary: true,
                },
                render_merged_image,
                true,
                None,
                Some(debug),
            ));
        }

        let Some(matched) = chosen_match else {
            self.match_not_found_count += 1;
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredAlignmentFailed,
                render_merged_image,
                false,
                None,
                Some(StitchAlignmentDebugInfo {
                    path: StitchAlignmentPath::AlignmentFailed,
                    used_vision_estimate: vision_alignment_estimate.is_some(),
                    confidence: 0.0,
                    pixel_score: None,
                    total_score: None,
                    append_delta_y: None,
                    vision_agreement_count:
                        vision_alignment_estimate.map_or(0, |v| v.agreement_count),
                }),
            ));
        };

        let blank_limit = ScrollingCaptureOffsetVerifier::blank_crossing_limit(
            raster.height,
            self.header_height,
            self.footer_height,
        );
        if matched.is_blank_overlap && self.consecutive_blank_rows + matched.delta_y > blank_limit {
            let debug = StitchAlignmentDebugInfo {
                path: StitchAlignmentPath::DuplicateBoundary,
                used_vision_estimate: vision_alignment_estimate.is_some(),
                confidence: matcher_confidence(&matched),
                pixel_score: Some(matched.pixel_score),
                total_score: Some(matched.total_score),
                append_delta_y: None,
                vision_agreement_count: vision_alignment_estimate.map_or(0, |v| v.agreement_count),
            };
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredNoMovement {
                    likely_reached_boundary: true,
                },
                render_merged_image,
                true,
                None,
                Some(debug),
            ));
        }

        // Release borrow of verification before mutating self.
        drop(verification);

        let (voted_edges, voted_sides) = self.sticky.vote_on_pair(
            &previous_luma,
            &current_luma,
            matched.delta_y,
            StaticSides::new(inferred_leading, inferred_trailing),
        );

        let eff_header = inferred_header.max(voted_edges.top);
        let eff_footer = inferred_footer.max(voted_edges.bottom);
        if let Some((x_start, x_end)) =
            matching_column_bounds(previous_luma.width, inferred_leading, inferred_trailing)
        {
            self.edge_dimming.observe(
                &previous_luma,
                &current_luma,
                matched.delta_y,
                eff_header,
                eff_footer,
                x_start,
                Some(x_end),
            );
        }

        if self.merge_direction == MergeDirection::Unresolved {
            self.merge_direction = matched.direction;
            self.header_height = eff_header;
            self.footer_height = eff_footer;
            self.leading_static_width = inferred_leading.max(voted_sides.leading);
            self.trailing_static_width = inferred_trailing.max(voted_sides.trailing);
            self.bootstrap_content_slices(&base_raster);
        } else {
            self.header_height = self.header_height.max(voted_edges.top);
            self.footer_height = self.footer_height.max(voted_edges.bottom);
            self.leading_static_width = self.leading_static_width.max(voted_sides.leading);
            self.trailing_static_width = self.trailing_static_width.max(voted_sides.trailing);
        }

        let current_height = self.output_height();
        let remaining_height = max_output_height.saturating_sub(current_height) as usize;
        if remaining_height == 0 {
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::ReachedHeightLimit,
                render_merged_image,
                false,
                None,
                Some(make_alignment_debug_info(
                    &matched,
                    StitchAlignmentPath::HeightLimit,
                    vision_alignment_estimate,
                    None,
                )),
            ));
        }

        let accepted_delta = matched.delta_y.min(remaining_height);
        if self
            .slice_start_row(matched.direction, &raster, matched.delta_y)
            .is_none()
        {
            self.match_not_found_count += 1;
            self.last_luma = Some(previous_luma);
            return Some(self.current_update(
                StitchOutcome::IgnoredAlignmentFailed,
                render_merged_image,
                false,
                None,
                Some(StitchAlignmentDebugInfo {
                    path: StitchAlignmentPath::AlignmentFailed,
                    used_vision_estimate: vision_alignment_estimate.is_some(),
                    confidence: 0.0,
                    pixel_score: Some(matched.pixel_score),
                    total_score: Some(matched.total_score),
                    append_delta_y: None,
                    vision_agreement_count:
                        vision_alignment_estimate.map_or(0, |v| v.agreement_count),
                }),
            ));
        }

        self.advance_tail(&last_raster, &raster, matched.delta_y, accepted_delta);
        self.last_raster = Some(raster);
        self.last_luma = Some(current_luma);
        self.last_match = Some(Match {
            direction: matched.direction,
            delta_y: accepted_delta,
            pixel_score: matched.pixel_score,
            total_score: matched.total_score,
            strong_band_count: matched.strong_band_count,
            band_count: matched.band_count,
            worst_band_score: matched.worst_band_score,
            band_variance: matched.band_variance,
            confirmed_by_frames: matched.confirmed_by_frames,
            is_blank_overlap: matched.is_blank_overlap,
        });
        self.match_not_found_count = 0;
        self.consecutive_blank_rows = if matched.is_blank_overlap {
            self.consecutive_blank_rows + accepted_delta
        } else {
            0
        };
        self.accepted_frame_count += 1;
        self.cached_merged_image = None;

        let clipped = accepted_delta < matched.delta_y;
        let outcome = if clipped {
            StitchOutcome::ReachedHeightLimit
        } else {
            StitchOutcome::Appended(accepted_delta as u32)
        };
        let debug_path = if clipped {
            StitchAlignmentPath::HeightLimit
        } else {
            alignment_path
        };

        Some(self.current_update(
            outcome,
            render_merged_image,
            false,
            None,
            Some(make_alignment_debug_info(
                &matched,
                debug_path,
                vision_alignment_estimate,
                Some(accepted_delta as u32),
            )),
        ))
    }

    /// Concatenates committed slices, the uncommitted tail, and the footer band
    /// into the final stitched `RgbaImage` (cached until the next append).
    pub fn merged_image(&mut self) -> Option<RgbaImage> {
        if let Some(cached) = &self.cached_merged_image {
            return Some(cached.clone());
        }
        let base = self.base_raster.as_ref()?;
        let width = base.width;
        let bytes_per_row = base.bytes_per_row;
        let height = self.output_height() as usize;
        if height == 0 {
            return None;
        }

        let slices = self.rendered_slices();
        let mut merged_pixels = vec![0u8; height * bytes_per_row];
        let mut dest_row = 0usize;
        for slice in slices {
            slice.raster.copy_rows_into(
                slice.start_row,
                slice.row_count,
                &mut merged_pixels,
                dest_row,
            );
            dest_row += slice.row_count;
        }

        let img = RgbaImage::from_raw(width as u32, height as u32, merged_pixels)?;
        self.cached_merged_image = Some(img.clone());
        Some(img)
    }

    /// Renders a downscaled thumbnail from the current rendered slices without
    /// caching or mutating `cached_merged_image`.
    pub fn preview_image(&self, max_pixel_width: u32, max_pixel_height: u32) -> Option<RgbaImage> {
        let base = self.base_raster.as_ref()?;
        let out_height = self.output_height() as usize;
        if out_height == 0 || base.width == 0 {
            return None;
        }
        let safe_max_w = max_pixel_width.max(1) as f64;
        let safe_max_h = max_pixel_height.max(1) as f64;
        let target_scale = 1.0_f64
            .min(safe_max_w / (base.width as f64))
            .min(safe_max_h / (out_height as f64));
        let target_w = ((base.width as f64) * target_scale).round().max(1.0) as usize;
        let target_h = ((out_height as f64) * target_scale).round().max(1.0) as usize;

        let slices = self.rendered_slices();
        let mut out_pixels = vec![0u8; target_w * target_h * 4];

        // Map each target row to its source slice & row using nearest/bilinear lookup.
        for ty in 0..target_h {
            let src_y = ((ty as f64 + 0.5) * (out_height as f64) / (target_h as f64))
                .floor()
                .min((out_height - 1) as f64) as usize;

            // Locate slice containing `src_y`.
            let mut acc = 0usize;
            let mut chosen: Option<(&ContentSlice, usize)> = None;
            for slice in &slices {
                if src_y < acc + slice.row_count {
                    chosen = Some((slice, slice.start_row + (src_y - acc)));
                    break;
                }
                acc += slice.row_count;
            }
            let Some((slice, slice_row)) = chosen else {
                continue;
            };
            let src_row_offset = slice_row * slice.raster.bytes_per_row;
            let dst_row_offset = ty * target_w * 4;

            for tx in 0..target_w {
                let src_x = ((tx as f64 + 0.5) * (base.width as f64) / (target_w as f64))
                    .floor()
                    .min((base.width - 1) as f64) as usize;
                let s_idx = src_row_offset + src_x * 4;
                let d_idx = dst_row_offset + tx * 4;
                out_pixels[d_idx..d_idx + 4]
                    .copy_from_slice(&slice.raster.pixels[s_idx..s_idx + 4]);
            }
        }

        RgbaImage::from_raw(target_w as u32, target_h as u32, out_pixels)
    }

    fn current_update(
        &mut self,
        outcome: StitchOutcome,
        include_merged_image: bool,
        likely_reached_boundary: bool,
        safety: Option<StitchSafety>,
        alignment_debug: Option<StitchAlignmentDebugInfo>,
    ) -> StitchUpdate {
        let merged = if include_merged_image {
            self.merged_image()
        } else {
            self.cached_merged_image.clone()
        };
        let resolved_safety = safety.unwrap_or_else(|| match outcome {
            StitchOutcome::Initialized
            | StitchOutcome::Appended(_)
            | StitchOutcome::IgnoredNoMovement { .. }
            | StitchOutcome::ReachedHeightLimit => StitchSafety::Confirmed,
            StitchOutcome::IgnoredAlignmentFailed => {
                StitchSafety::Unsafe("alignment-failed".to_string())
            }
        });

        StitchUpdate {
            outcome,
            merged_image: merged,
            accepted_frame_count: self.accepted_frame_count,
            output_height: self.output_height(),
            match_failure_count: self.match_not_found_count,
            merge_direction: self.merge_direction,
            likely_reached_boundary,
            safety: resolved_safety,
            alignment_debug,
        }
    }

    fn bootstrap_content_slices(&mut self, base_raster: &RasterImage) {
        let content_bottom = base_raster.height.saturating_sub(self.footer_height);
        let content_height = content_bottom.saturating_sub(self.header_height).max(1);
        let clearance = self.edge_clearance().min(content_height.saturating_sub(1));
        let tail_start = content_bottom.saturating_sub(clearance);
        self.tail_start_row = Some(tail_start);
        self.content_slices = if tail_start > 0 {
            vec![ContentSlice {
                raster: base_raster.rows(0, tail_start),
                start_row: 0,
                row_count: tail_start,
            }]
        } else {
            Vec::new()
        };
    }

    fn rendered_slices(&self) -> Vec<ContentSlice> {
        if self.merge_direction == MergeDirection::Unresolved {
            return self.content_slices.clone();
        }
        let Some(last) = &self.last_raster else {
            return self.content_slices.clone();
        };
        let content_bottom = last.height.saturating_sub(self.footer_height);
        let mut slices = self.content_slices.clone();
        let tail_rows = self.tail_row_count();
        if tail_rows > 0 {
            slices.push(ContentSlice {
                raster: last.clone(),
                start_row: content_bottom - tail_rows,
                row_count: tail_rows,
            });
        }
        if self.footer_height > 0 {
            slices.push(ContentSlice {
                raster: last.clone(),
                start_row: content_bottom,
                row_count: self.footer_height,
            });
        }
        slices
    }

    fn advance_tail(
        &mut self,
        previous: &RasterImage,
        current: &RasterImage,
        delta_y: usize,
        accepted_delta: usize,
    ) {
        let previous_content_bottom = previous.height.saturating_sub(self.footer_height);
        let content_bottom = current.height.saturating_sub(self.footer_height);
        let mut tail_start = self
            .tail_start_row
            .unwrap_or(previous_content_bottom)
            .min(previous_content_bottom);

        let hidden_end = (self.header_height + delta_y).min(previous_content_bottom);
        if hidden_end > tail_start {
            self.commit_rows(previous, tail_start, hidden_end - tail_start);
            tail_start = hidden_end;
        }

        let mut tail_top = tail_start.saturating_sub(delta_y).min(content_bottom);

        if accepted_delta < delta_y {
            let clipped_end = content_bottom.saturating_sub(delta_y) + accepted_delta;
            if clipped_end > tail_top {
                self.commit_rows(current, tail_top, clipped_end - tail_top);
            }
            self.tail_start_row = Some(content_bottom);
            return;
        }

        let clean_end = content_bottom.saturating_sub(self.edge_clearance());
        if clean_end > tail_top {
            let clean = clean_end - tail_top;
            self.commit_rows(current, tail_top, clean);
            tail_top += clean;
        }
        self.tail_start_row = Some(tail_top);
    }

    fn commit_rows(&mut self, raster: &RasterImage, start_row: usize, row_count: usize) {
        if row_count == 0 {
            return;
        }
        self.content_slices.push(ContentSlice {
            raster: raster.rows(start_row, row_count),
            start_row: 0,
            row_count,
        });
    }

    fn make_offset_verification<'a>(
        &self,
        previous_luma: &'a LumaPlane,
        current_luma: &'a LumaPlane,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
    ) -> OffsetVerification<'a> {
        let cols = matching_column_bounds(
            previous_luma.width,
            leading_static_width,
            trailing_static_width,
        );
        let verif_footer = self.edge_dimming.verification_footer(
            footer_height,
            header_height,
            previous_luma.height,
        );
        let plan = ScrollingCaptureOffsetVerifier::plan(
            previous_luma,
            current_luma,
            header_height,
            verif_footer,
            cols.map_or(0, |c| c.0),
            cols.map(|c| c.1),
        );
        OffsetVerification::new(plan, previous_luma.height)
    }

    fn slice_start_row(
        &self,
        direction: MergeDirection,
        raster: &RasterImage,
        delta_y: usize,
    ) -> Option<usize> {
        let content_bottom = raster.height.saturating_sub(self.footer_height);
        match direction {
            MergeDirection::AppendFromBottom => {
                let start_row = content_bottom.checked_sub(delta_y)?;
                (start_row >= self.header_height).then_some(start_row)
            }
            MergeDirection::AppendFromTop => {
                let start_row = self.header_height;
                (start_row + delta_y <= content_bottom).then_some(start_row)
            }
            MergeDirection::Unresolved => None,
        }
    }

    fn content_difference(
        &self,
        previous: &RasterImage,
        current: &RasterImage,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
    ) -> f64 {
        let content_height = previous
            .height
            .saturating_sub(header_height + footer_height);
        if content_height <= 24 {
            return 255.0;
        }
        let Some((x_start, x_end)) =
            matching_column_bounds(previous.width, leading_static_width, trailing_static_width)
        else {
            return 255.0;
        };

        let col_stride = ((x_end - x_start) / 72).max(2);
        let band_height = (content_height / 8).clamp(12, 24);
        let band_count = 8usize;
        let mut total = 0.0f64;
        let mut count = 0usize;

        for idx in 0..band_count {
            let ratio = (idx + 1) as f64 / (band_count + 1) as f64;
            let avail = content_height.saturating_sub(band_height);
            let row = header_height + avail.min(((avail as f64) * ratio) as usize);
            total += previous.block_difference(
                current,
                row,
                row,
                band_height,
                x_start,
                x_end,
                col_stride,
                2,
            );
            count += 1;
        }

        if count > 0 {
            total / (count as f64)
        } else {
            255.0
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn best_match(
        &self,
        previous: &RasterImage,
        current: &RasterImage,
        verification: &mut OffsetVerification<'_>,
        requires_expected_travel: bool,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
        expected_signed_delta_pixels: Option<i32>,
        requested_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        search_mode: MatchSearchMode,
    ) -> Option<Match> {
        let content_height = previous
            .height
            .saturating_sub(header_height + footer_height);
        let expected_delta_pixels = expected_signed_delta_pixels.map(|v| v.unsigned_abs() as usize);
        let expectations: Vec<usize> = [expected_delta_pixels, requested_delta_pixels]
            .into_iter()
            .flatten()
            .filter(|&v| v > 24)
            .collect();

        let broad_range = self.broad_delta_range(
            content_height,
            expected_delta_pixels,
            vision_alignment_estimate,
            search_mode,
        )?;

        let directions = if self.merge_direction == MergeDirection::Unresolved {
            vec![MergeDirection::AppendFromBottom]
        } else {
            vec![self.merge_direction]
        };

        let focused_range = self.focused_delta_range(
            &broad_range,
            expected_delta_pixels,
            vision_alignment_estimate,
            search_mode,
        );

        let mut search_result = self.search_best_match(
            previous,
            current,
            header_height,
            footer_height,
            leading_static_width,
            trailing_static_width,
            &directions,
            focused_range.clone().unwrap_or_else(|| broad_range.clone()),
            expected_delta_pixels,
            vision_alignment_estimate,
            search_mode,
        );

        let need_broad = !self.is_acceptable(
            search_result.as_ref().map(|r| &r.best),
            expected_delta_pixels,
            vision_alignment_estimate,
            search_mode,
        ) || self.is_ambiguous(search_result.as_ref(), expected_delta_pixels);

        if need_broad && focused_range.is_some() {
            let broader = self.search_best_match(
                previous,
                current,
                header_height,
                footer_height,
                leading_static_width,
                trailing_static_width,
                &directions,
                broad_range.clone(),
                expected_delta_pixels,
                vision_alignment_estimate,
                search_mode,
            );
            let broader_score = broader.as_ref().map_or(f64::MAX, |r| r.best.total_score);
            let current_score = search_result
                .as_ref()
                .map_or(f64::MAX, |r| r.best.total_score);
            if broader_score < current_score {
                search_result = broader;
            }
        }

        let matches_expected_step = |delta_y: usize| -> bool {
            expectations
                .iter()
                .any(|&exp| delta_y.abs_diff(exp) <= (exp / 10).max(12))
        };

        let vision_confirms = |delta_y: usize| -> bool {
            let Some(est) = vision_alignment_estimate else {
                return false;
            };
            if est.agreement_count < 2 || est.delta_y == 0 {
                return false;
            }
            let tol = (est.delta_y / 4).max(24);
            delta_y.abs_diff(est.delta_y) <= tol
        };

        let is_plausible_travel = |delta_y: usize, v_confirms: bool| -> bool {
            let Some(&largest) = expectations.iter().max() else {
                return true;
            };
            if matches_expected_step(delta_y) {
                return true;
            }
            delta_y > largest && v_confirms
        };

        if let Some(res) = &search_result {
            let best = &res.best;
            if best.direction == MergeDirection::AppendFromBottom
                && verification.verdict(best.delta_y) == Verdict::Verified
                && fits_any_expectation(best.delta_y, &expectations)
                && is_plausible_travel(best.delta_y, vision_confirms(best.delta_y))
            {
                let mut confirmed = best.clone();
                confirmed.confirmed_by_frames = true;
                return Some(confirmed);
            }
        }

        if let Some(confirmed) = self.swept_verified_match(
            &broad_range,
            previous,
            current,
            search_result.as_ref().map(|r| &r.best),
            &expectations,
            header_height,
            footer_height,
            leading_static_width,
            trailing_static_width,
            vision_alignment_estimate,
            requires_expected_travel,
            verification,
        ) {
            return Some(confirmed);
        }

        if let Some(&blank_step) = expectations
            .iter()
            .find(|&&exp| verification.verdict(exp) == Verdict::Blank)
            && let Some(metrics) = self.overlap_metrics(
                previous,
                current,
                MergeDirection::AppendFromBottom,
                blank_step,
                header_height,
                footer_height,
                leading_static_width,
                trailing_static_width,
            )
        {
            return Some(Match {
                direction: MergeDirection::AppendFromBottom,
                delta_y: blank_step,
                pixel_score: metrics.average_difference,
                total_score: metrics.average_difference,
                strong_band_count: metrics.strong_band_count,
                band_count: metrics.band_count,
                worst_band_score: metrics.worst_difference,
                band_variance: metrics.variance,
                confirmed_by_frames: true,
                is_blank_overlap: true,
            });
        }

        let res = search_result?;
        if verification.verdict(res.best.delta_y) != Verdict::Rejected
            && self.is_acceptable(
                Some(&res.best),
                expected_delta_pixels,
                vision_alignment_estimate,
                search_mode,
            )
            && !self.is_ambiguous(Some(&res), expected_delta_pixels)
        {
            Some(res.best)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn swept_verified_match(
        &self,
        delta_range: &RangeInclusive<usize>,
        previous: &RasterImage,
        current: &RasterImage,
        search_best: Option<&Match>,
        expectations: &[usize],
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        requires_expected_travel: bool,
        verification: &mut OffsetVerification<'_>,
    ) -> Option<Match> {
        let lower = *delta_range.start();
        let upper = *delta_range.end();
        let coarse_step = (upper.saturating_sub(lower) / 220).max(2);

        let mut probes = BTreeSet::new();
        for &exp in expectations {
            let fine_l = lower.max(exp / 2);
            let fine_u = upper.min(exp.saturating_mul(2));
            for d in fine_l..=fine_u {
                probes.insert(d);
            }
        }
        for candidate in [
            search_best.map(|m| m.delta_y),
            vision_alignment_estimate.map(|v| v.delta_y),
        ]
        .into_iter()
        .flatten()
        {
            let cl = lower.max(candidate.saturating_sub(8));
            let cu = upper.min(candidate + 8);
            for d in cl..=cu {
                probes.insert(d);
            }
        }
        for d in lower..=upper {
            probes.insert(d);
        }

        let runs = ScrollingCaptureOffsetVerifier::collect_runs_from_probes(
            &probes,
            coarse_step * 2,
            |d| verification.verdict(d),
        );
        if runs.is_empty() {
            return None;
        }

        let chosen_center = ScrollingCaptureOffsetVerifier::choose_run_center(
            &runs,
            expectations,
            requires_expected_travel,
        )?;
        let chosen_run = runs.iter().find(|r| r[r.len() / 2] == chosen_center)?;
        let run_start = *chosen_run.first()?;
        let run_end = *chosen_run.last()?;

        let mut delta_y = chosen_center;
        if let Some(sb) = search_best {
            if sb.direction == MergeDirection::AppendFromBottom
                && sb.delta_y >= run_start.saturating_sub(coarse_step)
                && sb.delta_y <= run_end + coarse_step
                && verification.verdict(sb.delta_y) == Verdict::Verified
            {
                delta_y = sb.delta_y;
            }
        } else if let Some(&exp) = expectations.iter().find(|&&e| {
            e >= run_start.saturating_sub(coarse_step)
                && e <= run_end + coarse_step
                && verification.verdict(e) == Verdict::Verified
        }) {
            delta_y = exp;
        } else {
            let rl = lower.max(chosen_center.saturating_sub(coarse_step));
            let ru = upper.min(chosen_center + coarse_step);
            let refined: Vec<usize> = (rl..=ru)
                .filter(|&d| verification.verdict(d) == Verdict::Verified)
                .collect();
            if !refined.is_empty() {
                delta_y = refined[refined.len() / 2];
            }
        }

        if delta_y < Self::MINIMUM_CONFIRMED_DELTA {
            return None;
        }

        let metrics = self.overlap_metrics(
            previous,
            current,
            MergeDirection::AppendFromBottom,
            delta_y,
            header_height,
            footer_height,
            leading_static_width,
            trailing_static_width,
        )?;

        Some(Match {
            direction: MergeDirection::AppendFromBottom,
            delta_y,
            pixel_score: metrics.average_difference,
            total_score: metrics.average_difference,
            strong_band_count: metrics.strong_band_count,
            band_count: metrics.band_count,
            worst_band_score: metrics.worst_difference,
            band_variance: metrics.variance,
            confirmed_by_frames: true,
            is_blank_overlap: false,
        })
    }

    fn broad_delta_range(
        &self,
        content_height: usize,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        search_mode: MatchSearchMode,
    ) -> Option<RangeInclusive<usize>> {
        let default_min_overlap = ((content_height as f64 * 0.26) as usize).max(160);
        let aggressive_min_overlap = ((content_height as f64 * 0.16) as usize).max(96);
        let default_min_delta = (content_height / 28).clamp(14, 120);

        let (signal_min_delta, signal_min_overlap) = if search_mode == MatchSearchMode::Guided
            && expected_delta_pixels.is_some_and(|v| v > 0)
        {
            let exp = expected_delta_pixels.unwrap();
            ((exp / 2).max(12), content_height.saturating_sub(exp))
        } else if search_mode == MatchSearchMode::Guided && self.last_match.is_some() {
            let last_dy = self.last_match.as_ref().unwrap().delta_y;
            (
                (last_dy / 2).max(12),
                content_height.saturating_sub(last_dy),
            )
        } else {
            (default_min_delta, default_min_overlap)
        };

        let mut minimum_overlap_floor = aggressive_min_overlap;
        let mut preferred_min_overlap = signal_min_overlap;

        if let Some(est) = vision_alignment_estimate
            && est.delta_y > 0
        {
            let vision_floor = if est.agreement_count >= 2 {
                ((content_height as f64 * 0.08) as usize).max(56)
            } else {
                aggressive_min_overlap
            };
            minimum_overlap_floor = minimum_overlap_floor.min(vision_floor);
            preferred_min_overlap = preferred_min_overlap
                .min(vision_floor.max(content_height.saturating_sub(est.delta_y)));
        }

        let min_delta = default_min_delta.min(signal_min_delta);
        let min_overlap = minimum_overlap_floor.max(default_min_overlap.min(preferred_min_overlap));
        let max_delta = min_delta.max(content_height.saturating_sub(min_overlap));
        if max_delta > min_delta {
            Some(min_delta..=max_delta)
        } else {
            None
        }
    }

    fn focused_delta_range(
        &self,
        broad_range: &RangeInclusive<usize>,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        search_mode: MatchSearchMode,
    ) -> Option<RangeInclusive<usize>> {
        if search_mode != MatchSearchMode::Guided && vision_alignment_estimate.is_none() {
            return None;
        }
        let mut centers = Vec::new();
        if let Some(exp) = expected_delta_pixels
            && exp > 0
        {
            centers.push(exp.clamp(*broad_range.start(), *broad_range.end()));
        }
        if let Some(last) = &self.last_match
            && last_match_agrees_with_expected(last.delta_y, expected_delta_pixels)
        {
            centers.push(last.delta_y.clamp(*broad_range.start(), *broad_range.end()));
        }
        if let Some(est) = vision_alignment_estimate
            && est.delta_y > 0
        {
            let clamped = est.delta_y.clamp(*broad_range.start(), *broad_range.end());
            let repeats = (est.agreement_count + 1).max(2);
            for _ in 0..repeats {
                centers.push(clamped);
            }
        }
        if centers.is_empty() {
            return None;
        }

        let sum: usize = centers.iter().sum();
        let center = ((sum as f64) / (centers.len() as f64)).round() as usize;
        let spread = (center / 2 + 12).clamp(28, 96);
        let lower = (*broad_range.start()).max(center.saturating_sub(spread));
        let upper = (*broad_range.end()).min(center + spread);
        if lower < upper {
            Some(lower..=upper)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_best_match(
        &self,
        previous: &RasterImage,
        current: &RasterImage,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
        directions: &[MergeDirection],
        delta_range: RangeInclusive<usize>,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        search_mode: MatchSearchMode,
    ) -> Option<MatchSearchResult> {
        let content_height = previous
            .height
            .saturating_sub(header_height + footer_height);
        let coarse_step = (content_height / 160).clamp(2, 10);
        let mut coarse_candidates = Vec::new();

        for &direction in directions {
            let mut delta = *delta_range.start();
            while delta <= *delta_range.end() {
                if let Some(metrics) = self.overlap_metrics(
                    previous,
                    current,
                    direction,
                    delta,
                    header_height,
                    footer_height,
                    leading_static_width,
                    trailing_static_width,
                ) {
                    let total_score = metrics.average_difference
                        + consistency_penalty(&metrics, search_mode)
                        + self.prior_penalty(
                            delta,
                            expected_delta_pixels,
                            vision_alignment_estimate,
                            direction,
                            search_mode,
                        );
                    coarse_candidates.push(Match {
                        direction,
                        delta_y: delta,
                        pixel_score: metrics.average_difference,
                        total_score,
                        strong_band_count: metrics.strong_band_count,
                        band_count: metrics.band_count,
                        worst_band_score: metrics.worst_difference,
                        band_variance: metrics.variance,
                        confirmed_by_frames: false,
                        is_blank_overlap: false,
                    });
                }
                delta += coarse_step;
            }
        }

        let coarse_best = coarse_candidates
            .iter()
            .min_by(|a, b| a.total_score.total_cmp(&b.total_score))?
            .clone();

        let refine_radius = (coarse_step * 2).max(8);
        let refine_start =
            (*delta_range.start()).max(coarse_best.delta_y.saturating_sub(refine_radius));
        let refine_end = (*delta_range.end()).min(coarse_best.delta_y + refine_radius);
        let mut refined_best = coarse_best.clone();

        for delta in refine_start..=refine_end {
            if let Some(metrics) = self.overlap_metrics(
                previous,
                current,
                coarse_best.direction,
                delta,
                header_height,
                footer_height,
                leading_static_width,
                trailing_static_width,
            ) {
                let total_score = metrics.average_difference
                    + consistency_penalty(&metrics, search_mode)
                    + self.prior_penalty(
                        delta,
                        expected_delta_pixels,
                        vision_alignment_estimate,
                        coarse_best.direction,
                        search_mode,
                    );
                if total_score < refined_best.total_score {
                    refined_best = Match {
                        direction: coarse_best.direction,
                        delta_y: delta,
                        pixel_score: metrics.average_difference,
                        total_score,
                        strong_band_count: metrics.strong_band_count,
                        band_count: metrics.band_count,
                        worst_band_score: metrics.worst_difference,
                        band_variance: metrics.variance,
                        confirmed_by_frames: false,
                        is_blank_overlap: false,
                    };
                }
            }
        }

        let ambiguity_window = (coarse_step * 3).max(24);
        let runner_up = coarse_candidates
            .into_iter()
            .filter(|c| {
                c.direction != refined_best.direction
                    || c.delta_y.abs_diff(refined_best.delta_y) > ambiguity_window
            })
            .min_by(|a, b| a.total_score.total_cmp(&b.total_score));

        Some(MatchSearchResult {
            best: refined_best,
            runner_up,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn overlap_metrics(
        &self,
        previous: &RasterImage,
        current: &RasterImage,
        direction: MergeDirection,
        delta_y: usize,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
    ) -> Option<OverlapMetrics> {
        let content_height = previous
            .height
            .saturating_sub(header_height + footer_height);
        let overlap_height = content_height.checked_sub(delta_y)?;
        if overlap_height <= 24 {
            return None;
        }
        let (x_start, x_end) =
            matching_column_bounds(previous.width, leading_static_width, trailing_static_width)?;

        let col_stride = ((x_end - x_start) / 72).max(2);
        let band_count = (overlap_height / 80).clamp(6, 10);
        let band_height = (overlap_height / (band_count + 1).max(3)).clamp(12, 28);
        let mut differences = Vec::with_capacity(band_count);

        for idx in 0..band_count {
            let ratio = (idx + 1) as f64 / (band_count + 1) as f64;
            let avail = overlap_height.saturating_sub(band_height);
            let row_offset = avail.min(((avail as f64) * ratio) as usize);

            let (prev_row, curr_row) = match direction {
                MergeDirection::AppendFromBottom => (
                    header_height + delta_y + row_offset,
                    header_height + row_offset,
                ),
                MergeDirection::AppendFromTop => (
                    header_height + row_offset,
                    header_height + delta_y + row_offset,
                ),
                MergeDirection::Unresolved => return None,
            };

            let diff = previous.block_difference(
                current,
                prev_row,
                curr_row,
                band_height,
                x_start,
                x_end,
                col_stride,
                2,
            );
            differences.push(diff);
        }

        if differences.is_empty() {
            return None;
        }
        let avg = differences.iter().sum::<f64>() / (differences.len() as f64);
        let strong_thresh = (avg * 0.92).clamp(8.2, 10.5);
        let strong_band_count = differences.iter().filter(|&&d| d <= strong_thresh).count();
        let worst = differences.iter().copied().fold(avg, f64::max);
        let variance = differences
            .iter()
            .map(|&d| {
                let delta = d - avg;
                delta * delta
            })
            .sum::<f64>()
            / (differences.len() as f64);

        Some(OverlapMetrics {
            average_difference: avg,
            strong_band_count,
            band_count: differences.len(),
            worst_difference: worst,
            variance,
        })
    }

    fn prior_penalty(
        &self,
        delta_y: usize,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        direction: MergeDirection,
        search_mode: MatchSearchMode,
    ) -> f64 {
        let mut penalty = 0.0f64;

        if search_mode == MatchSearchMode::Guided {
            if let Some(exp) = expected_delta_pixels
                && exp > 0
            {
                penalty += deviation_penalty(delta_y, exp, 22.0);
                let large_leap = (exp * 2).max(exp + 180);
                if delta_y > large_leap {
                    penalty += 14.0;
                }
            }
            if let Some(last) = &self.last_match
                && last_match_agrees_with_expected(last.delta_y, expected_delta_pixels)
            {
                penalty += deviation_penalty(delta_y, last.delta_y, 18.0);
                let large_leap = (last.delta_y * 2).max(last.delta_y + 160);
                if delta_y > large_leap {
                    penalty += 10.0;
                }
            }
        }

        if let Some(est) = vision_alignment_estimate
            && est.delta_y > 0
        {
            let agreement_bonus = (est.agreement_count.saturating_sub(1) as f64) * 6.0;
            let spread_discount = (est.delta_spread.min(12) as f64) * 0.4;
            let base_w = if search_mode == MatchSearchMode::Guided {
                24.0
            } else {
                30.0
            };
            let weight = base_w + agreement_bonus - spread_discount;
            penalty += deviation_penalty(delta_y, est.delta_y, weight);
            let large_leap = (est.delta_y * 2)
                .max(est.delta_y + (148usize.saturating_sub(est.agreement_count * 18)).max(96));
            if delta_y > large_leap {
                penalty += if search_mode == MatchSearchMode::Guided {
                    8.0
                } else {
                    12.0
                };
            }
        }

        if self.merge_direction != MergeDirection::Unresolved && direction != self.merge_direction {
            penalty += 1_000.0;
        }

        penalty
    }

    fn is_verified_settled_partial_match(
        &self,
        m: &Match,
        expected_delta_pixels: usize,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        allowed: bool,
    ) -> bool {
        if !allowed || m.delta_y >= expected_delta_pixels {
            return false;
        }
        let Some(est) = vision_alignment_estimate else {
            return false;
        };
        if est.agreement_count < 2 {
            return false;
        }
        est.delta_y.abs_diff(m.delta_y) <= 2
            && m.pixel_score < 2.0
            && m.band_variance < 2.0
            && matcher_confidence(m) >= 0.9
    }

    fn strongly_contradicts_known_step(
        &self,
        m: &Match,
        expected_delta_pixels: usize,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
    ) -> bool {
        let error = m.delta_y.abs_diff(expected_delta_pixels);
        let too_large = error > ((expected_delta_pixels as f64 * 1.35) as usize).max(48);
        let too_small = m.delta_y < (expected_delta_pixels / 2).max(18);
        if !too_large && !too_small {
            return false;
        }

        let confidence = matcher_confidence(m);
        let vision_delta = vision_alignment_estimate.map_or(0, |v| v.delta_y);
        let independently_strong = confidence >= 0.88
            && m.pixel_score < 6.5
            && vision_alignment_estimate.is_some_and(|v| v.agreement_count >= 2)
            && vision_delta > 0
            && vision_delta.abs_diff(m.delta_y) <= (expected_delta_pixels / 4).max(24)
            && error <= ((expected_delta_pixels as f64 * 0.65) as usize).max(56);

        !independently_strong
    }

    fn is_acceptable(
        &self,
        m: Option<&Match>,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
        search_mode: MatchSearchMode,
    ) -> bool {
        let Some(m) = m else {
            return false;
        };
        match search_mode {
            MatchSearchMode::Guided => {
                if m.pixel_score >= 18.0 || m.total_score >= 28.0 {
                    return false;
                }
            }
            MatchSearchMode::Recovery => {
                if m.pixel_score >= 20.5 || m.total_score >= 31.0 {
                    return false;
                }
            }
        }

        let required_strong = match search_mode {
            MatchSearchMode::Guided => (m.band_count / 2).max(3),
            MatchSearchMode::Recovery => (m.band_count / 3).max(3),
        };
        let band_credit =
            vision_alignment_estimate.map_or(0, |v| v.agreement_count.saturating_sub(1));
        if m.strong_band_count + band_credit < required_strong && m.pixel_score > 8.8 {
            return false;
        }

        let worst_cap = if search_mode == MatchSearchMode::Guided {
            26.0
        } else {
            29.0
        };
        if m.worst_band_score > worst_cap && m.band_variance > 18.0 {
            return false;
        }

        if let Some(exp) = expected_delta_pixels
            && exp > 0
        {
            let tol = exp.max(28);
            if m.delta_y.abs_diff(exp) > tol && m.pixel_score > 9.5 {
                return false;
            }
        }

        if let Some(est) = vision_alignment_estimate
            && est.delta_y > 0
        {
            let tol = match search_mode {
                MatchSearchMode::Guided => (est.delta_y / est.agreement_count.max(2)).max(20),
                MatchSearchMode::Recovery => ((est.delta_y as f64 * 0.65) as usize).max(32),
            };
            if m.delta_y.abs_diff(est.delta_y) > tol && m.pixel_score > 10.5 {
                return false;
            }
        }

        true
    }

    fn is_ambiguous(
        &self,
        search_result: Option<&MatchSearchResult>,
        expected_delta_pixels: Option<usize>,
    ) -> bool {
        let Some(res) = search_result else {
            return false;
        };
        let Some(runner_up) = &res.runner_up else {
            return false;
        };
        let best = &res.best;
        let score_gap = runner_up.total_score - best.total_score;
        let pixel_gap = runner_up.pixel_score - best.pixel_score;
        let delta_gap = runner_up.delta_y.abs_diff(best.delta_y);
        let direction_conflict = runner_up.direction != best.direction;

        if direction_conflict && score_gap < 2.4 {
            return true;
        }
        if delta_gap >= (best.delta_y / 3).max(40) && score_gap < 1.3 {
            return true;
        }
        if delta_gap >= (best.delta_y / 4).max(28) && pixel_gap < 0.9 && best.pixel_score > 8.5 {
            return true;
        }
        if best.pixel_score > 14.0 && score_gap < 2.0 {
            return true;
        }
        if let Some(exp) = expected_delta_pixels
            && exp > 0
        {
            let tol = (exp / 2).max(56);
            if best.delta_y.abs_diff(exp) > tol && score_gap < 3.2 {
                return true;
            }
        }
        false
    }

    fn should_validate_fast_guided_match(
        &self,
        m: &Option<Match>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
    ) -> bool {
        let Some(m) = m else {
            return true;
        };
        let Some(est) = vision_alignment_estimate else {
            return false;
        };
        if est.delta_y == 0 {
            return false;
        }
        matcher_confidence(m) < 0.82 || fast_guided_match_disagrees_with_vision(Some(m), Some(est))
    }

    fn is_likely_duplicate_boundary(
        &self,
        frame_difference: f64,
        m: Option<&Match>,
        expected_delta_pixels: Option<usize>,
        vision_alignment_estimate: Option<VisionAlignmentEstimate>,
    ) -> bool {
        if frame_difference >= 8.5 {
            return false;
        }
        if has_strong_vision_movement(vision_alignment_estimate) {
            return false;
        }
        let Some(m) = m else {
            return true;
        };
        let prior_delta = self.last_match.as_ref().map_or(0, |l| l.delta_y);
        let baseline_delta = prior_delta.max(expected_delta_pixels.unwrap_or(0));
        let suspicious_ceil = (baseline_delta / 2).max(prior_delta / 3).clamp(18, 36);
        let suspicious_mismatch = baseline_delta > 0 && m.delta_y < (baseline_delta / 2).max(18);
        let low_confidence = matcher_confidence(m) < 0.84;
        low_confidence || suspicious_mismatch || m.delta_y <= suspicious_ceil
    }

    /// Multi-scale normalized cross-correlation (NCC) alignment estimator over up to
    /// three content regions, mirroring multi-region clustering for recovery & cross-check.
    fn estimate_ncc_alignment(
        &self,
        previous: &LumaPlane,
        current: &LumaPlane,
        header_height: usize,
        footer_height: usize,
        leading_static_width: usize,
        trailing_static_width: usize,
    ) -> Option<VisionAlignmentEstimate> {
        let (x_start, x_end) =
            matching_column_bounds(previous.width, leading_static_width, trailing_static_width)?;
        let content_height = previous
            .height
            .saturating_sub(header_height + footer_height);
        if content_height <= 80 {
            return None;
        }

        let vertical_trim = (content_height / 24).clamp(6, 24);
        let start_row = header_height + vertical_trim;
        let row_count = content_height.saturating_sub(vertical_trim * 2);
        if row_count <= 64 {
            return None;
        }

        let mut regions = vec![(x_start, x_end, start_row, row_count)];
        let content_width = x_end - x_start;
        if content_width > 220 {
            let h_trim = (content_width / 8).clamp(14, 36);
            regions.push((x_start + h_trim, x_end - h_trim, start_row, row_count));
        }
        if row_count > 170 {
            let centered_rows = ((row_count as f64) * 0.72) as usize;
            let centered_rows = centered_rows.max(96);
            let centered_start = start_row + (row_count - centered_rows) / 2;
            regions.push((x_start, x_end, centered_start, centered_rows));
        }

        let mut samples = Vec::new();
        for (rx0, rx1, ry0, r_h) in regions {
            if let Some(dy) = estimate_ncc_translation(previous, current, rx0, rx1, ry0, r_h) {
                samples.push(dy);
            }
        }
        if samples.is_empty() {
            return None;
        }

        samples.sort_unstable();
        let mut best_cluster: Vec<usize> = Vec::new();
        for &sample in &samples {
            let tol = (sample / 10).max(6);
            let cluster: Vec<usize> = samples
                .iter()
                .copied()
                .filter(|&s| s.abs_diff(sample) <= tol)
                .collect();
            if cluster.len() > best_cluster.len() {
                best_cluster = cluster;
            }
        }

        let chosen = if best_cluster.is_empty() {
            samples
        } else {
            best_cluster
        };
        let delta_y = chosen[chosen.len() / 2];
        let spread = chosen
            .last()
            .copied()
            .unwrap_or(delta_y)
            .saturating_sub(chosen.first().copied().unwrap_or(delta_y));

        Some(VisionAlignmentEstimate {
            delta_y,
            agreement_count: chosen.len(),
            delta_spread: spread,
        })
    }
}

/// Multi-scale (coarse-to-fine) normalized cross-correlation translational estimator
/// on a cropped content region.
fn estimate_ncc_translation(
    previous: &LumaPlane,
    current: &LumaPlane,
    x_start: usize,
    x_end: usize,
    start_row: usize,
    row_count: usize,
) -> Option<usize> {
    let region_w = x_end.saturating_sub(x_start);
    if region_w < 16 || row_count < 32 {
        return None;
    }

    let max_useful_delta = row_count
        .saturating_sub((((row_count as f64) * 0.12) as usize).max(72))
        .max(18)
        .min(row_count.saturating_sub(16));
    if max_useful_delta < 6 {
        return None;
    }

    // Coarse scale factor: keep coarse dimension around ~96 samples horizontally and 4px vertical stride.
    let x_step_coarse = (region_w / 64).max(2);
    let y_step_coarse = 4usize;

    let mut best_coarse_dy = 0usize;
    let mut best_coarse_ncc = f64::NEG_INFINITY;

    let mut dy = 6usize;
    while dy <= max_useful_delta {
        let overlap_h = row_count - dy;
        if overlap_h < 24 {
            break;
        }
        let ncc = region_ncc(
            previous,
            current,
            x_start,
            x_end,
            start_row + dy,
            start_row,
            overlap_h,
            x_step_coarse,
            y_step_coarse,
        );
        if let Some(score) = ncc
            && score > best_coarse_ncc
        {
            best_coarse_ncc = score;
            best_coarse_dy = dy;
        }
        dy += y_step_coarse;
    }

    if !best_coarse_ncc.is_finite() || best_coarse_ncc < 0.45 {
        return None;
    }

    // Fine 1px refinement around the coarse peak.
    let x_step_fine = (region_w / 96).max(1);
    let y_step_fine = 2usize;
    let fine_low = best_coarse_dy.saturating_sub(y_step_coarse * 2).max(6);
    let fine_high = (best_coarse_dy + y_step_coarse * 2).min(max_useful_delta);

    let mut best_fine_dy = best_coarse_dy;
    let mut best_fine_ncc = f64::NEG_INFINITY;
    for candidate_dy in fine_low..=fine_high {
        let overlap_h = row_count - candidate_dy;
        if overlap_h < 16 {
            continue;
        }
        if let Some(score) = region_ncc(
            previous,
            current,
            x_start,
            x_end,
            start_row + candidate_dy,
            start_row,
            overlap_h,
            x_step_fine,
            y_step_fine,
        ) && score > best_fine_ncc
        {
            best_fine_ncc = score;
            best_fine_dy = candidate_dy;
        }
    }

    if best_fine_ncc.is_finite() && best_fine_ncc >= 0.55 {
        Some(best_fine_dy)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn region_ncc(
    previous: &LumaPlane,
    current: &LumaPlane,
    x_start: usize,
    x_end: usize,
    prev_y0: usize,
    curr_y0: usize,
    overlap_h: usize,
    x_step: usize,
    y_step: usize,
) -> Option<f64> {
    let mut sum_p = 0.0f64;
    let mut sum_c = 0.0f64;
    let mut sum_pp = 0.0f64;
    let mut sum_cc = 0.0f64;
    let mut sum_pc = 0.0f64;
    let mut n = 0usize;

    let mut ry = 0usize;
    while ry < overlap_h {
        let py = prev_y0 + ry;
        let cy = curr_y0 + ry;
        let mut x = x_start;
        while x < x_end {
            let p = f64::from(previous.value(x, py));
            let c = f64::from(current.value(x, cy));
            sum_p += p;
            sum_c += c;
            sum_pp += p * p;
            sum_cc += c * c;
            sum_pc += p * c;
            n += 1;
            x += x_step;
        }
        ry += y_step;
    }

    if n < 16 {
        return None;
    }
    let nf = n as f64;
    let var_p = sum_pp - (sum_p * sum_p) / nf;
    let var_c = sum_cc - (sum_c * sum_c) / nf;
    if var_p <= 1.0 * nf || var_c <= 1.0 * nf {
        return None;
    }
    let cov = sum_pc - (sum_p * sum_c) / nf;
    Some(cov / (var_p * var_c).sqrt())
}

fn consistency_penalty(metrics: &OverlapMetrics, search_mode: MatchSearchMode) -> f64 {
    if metrics.band_count == 0 {
        return 255.0;
    }
    let strong_ratio = (metrics.strong_band_count as f64) / (metrics.band_count as f64);
    let weak_bands = metrics.band_count.saturating_sub(metrics.strong_band_count);
    let mut penalty = (weak_bands as f64)
        * if search_mode == MatchSearchMode::Guided {
            1.1
        } else {
            0.9
        };
    if strong_ratio < 0.5 {
        penalty += (0.5 - strong_ratio)
            * if search_mode == MatchSearchMode::Guided {
                9.0
            } else {
                7.0
            };
    }
    if metrics.worst_difference > 18.0 {
        penalty += ((metrics.worst_difference - 18.0) * 0.4).min(6.0);
    }
    if metrics.variance > 14.0 {
        penalty += ((metrics.variance - 14.0) * 0.3).min(5.0);
    }
    penalty
}

fn deviation_penalty(candidate: usize, expected: usize, weight: f64) -> f64 {
    let baseline = expected.max(1) as f64;
    let deviation = (candidate.abs_diff(expected) as f64) / baseline;
    deviation * weight
}

fn last_match_agrees_with_expected(
    last_match_delta: usize,
    expected_delta_pixels: Option<usize>,
) -> bool {
    let Some(exp) = expected_delta_pixels else {
        return true;
    };
    if exp == 0 {
        return true;
    }
    let tol = (exp / 2).max(28);
    last_match_delta.abs_diff(exp) <= tol
}

fn matcher_confidence(m: &Match) -> f64 {
    let pixel_comp = (1.0 - m.pixel_score / 20.0).max(0.0);
    let total_comp = (1.0 - m.total_score / 32.0).max(0.0);
    let strong_comp = (m.strong_band_count as f64) / (m.band_count.max(1) as f64);
    let var_penalty = (m.band_variance / 30.0).min(1.0);
    let conf = pixel_comp * 0.4 + total_comp * 0.3 + strong_comp * 0.2 + (1.0 - var_penalty) * 0.1;
    conf.clamp(0.0, 1.0)
}

fn fast_guided_match_disagrees_with_vision(
    m: Option<&Match>,
    vision_alignment_estimate: Option<VisionAlignmentEstimate>,
) -> bool {
    let (Some(m), Some(est)) = (m, vision_alignment_estimate) else {
        return false;
    };
    if est.delta_y == 0 {
        return false;
    }
    let tol = if est.agreement_count >= 2 {
        (est.delta_y / 3).max(18)
    } else {
        (est.delta_y / 2).max(32)
    };
    m.delta_y.abs_diff(est.delta_y) > tol
}

fn has_strong_vision_movement(est: Option<VisionAlignmentEstimate>) -> bool {
    est.is_some_and(|v| v.agreement_count >= 2 && v.delta_y >= 10)
}

fn make_alignment_debug_info(
    m: &Match,
    path: StitchAlignmentPath,
    vision_alignment_estimate: Option<VisionAlignmentEstimate>,
    append_delta_y: Option<u32>,
) -> StitchAlignmentDebugInfo {
    StitchAlignmentDebugInfo {
        path,
        used_vision_estimate: vision_alignment_estimate.is_some(),
        confidence: matcher_confidence(m),
        pixel_score: Some(m.pixel_score),
        total_score: Some(m.total_score),
        append_delta_y,
        vision_agreement_count: vision_alignment_estimate.map_or(0, |v| v.agreement_count),
    }
}

fn matching_column_bounds(
    width: usize,
    leading_static_width: usize,
    trailing_static_width: usize,
) -> Option<(usize, usize)> {
    let safety_inset = (width / 48).max(10);
    let x_start = leading_static_width + safety_inset;
    let x_end = width.saturating_sub(trailing_static_width + safety_inset);
    if x_end.saturating_sub(x_start) >= (width / 5).max(48) {
        return Some((x_start, x_end));
    }
    let fallback_start = leading_static_width.min(width.saturating_sub(2));
    let fallback_end = (fallback_start + 1).max(width.saturating_sub(trailing_static_width));
    if fallback_end.saturating_sub(fallback_start) >= (width / 6).max(40) {
        Some((fallback_start, fallback_end))
    } else {
        None
    }
}

/// Normalizes committed scrolling-capture frames to a shared backing scale factor
/// without downscaling native 1x frames or re-resampling already-matching frames.
pub struct ScrollingCaptureCommitFrameNormalizer;

impl ScrollingCaptureCommitFrameNormalizer {
    pub fn normalize(
        image: RgbaImage,
        logical_width: u32,
        logical_height: u32,
        source_scale_factor: f64,
        minimum_output_scale_factor: f64,
    ) -> RgbaImage {
        let target_scale = source_scale_factor
            .max(minimum_output_scale_factor)
            .max(1.0);
        let target_w = (logical_width as f64 * target_scale).round().max(1.0) as u32;
        let target_h = (logical_height as f64 * target_scale).round().max(1.0) as u32;
        if image.width() == target_w && image.height() == target_h {
            return image;
        }
        image::imageops::resize(
            &image,
            target_w,
            target_h,
            image::imageops::FilterType::Lanczos3,
        )
    }
}

#[cfg(test)]
mod normalizer_tests {
    use super::*;

    #[test]
    fn normalize_keeps_native_1x_promotes_mixed_scale_and_skips_matching_2x() {
        let img_1x = RgbaImage::new(100, 50);
        let kept =
            ScrollingCaptureCommitFrameNormalizer::normalize(img_1x.clone(), 100, 50, 1.0, 1.0);
        assert_eq!(kept.dimensions(), (100, 50));

        let promoted = ScrollingCaptureCommitFrameNormalizer::normalize(img_1x, 100, 50, 1.0, 2.0);
        assert_eq!(promoted.dimensions(), (200, 100));

        let img_2x = RgbaImage::new(200, 100);
        let untouched = ScrollingCaptureCommitFrameNormalizer::normalize(img_2x, 100, 50, 2.0, 2.0);
        assert_eq!(untouched.dimensions(), (200, 100));
    }
}
