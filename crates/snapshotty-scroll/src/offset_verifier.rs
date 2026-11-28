use std::collections::BTreeSet;

use crate::edge_dimming::LumaPlane;

/// What the frames say about a candidate offset before turning it into a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence {
    /// Sampled rows carrying anything at all (judgeable or fixed chrome).
    pub rows_with_content: usize,
    /// Sampled rows carrying content that moved (not fixed chrome).
    pub informative_rows: usize,
    /// Informative rows that agree at the tested offset.
    pub matching_rows: usize,
}

impl Evidence {
    pub fn matching_fraction(&self) -> f64 {
        if self.informative_rows > 0 {
            (self.matching_rows as f64) / (self.informative_rows as f64)
        } else {
            0.0
        }
    }
}

/// Result of checking a candidate scroll offset against a frame pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    Rejected,
    /// The overlap is blank page (too few content rows to distinguish offsets).
    Blank,
    /// The overlap carries content, but not in a form this check can judge.
    NoEvidence,
}

impl Verdict {
    pub fn is_verified(self) -> bool {
        self == Self::Verified
    }
}

#[derive(Debug, Clone)]
struct PlanRow {
    y: usize,
    columns: Vec<usize>,
    values: Vec<i32>,
    has_content: bool,
    is_informative: bool,
}

/// Precomputed per-frame-pair verification plan over a `160x64` sample grid.
///
/// Captures which sampled rows carry content, which are fixed chrome, and where
/// along each row the horizontal contrast sits, plus optional bottom-fade masking.
#[derive(Debug, Clone)]
pub struct Plan<'a> {
    previous: &'a LumaPlane,
    rows: Vec<PlanRow>,
    content_top: usize,
    content_bottom: usize,
}

impl<'a> Plan<'a> {
    /// Counts how the frames answer at `offset`.
    pub fn evidence(&self, offset: usize) -> Option<Evidence> {
        if offset == 0 {
            return None;
        }
        let upper = self.content_bottom.checked_sub(offset)?;
        if upper.saturating_sub(self.content_top)
            < ScrollingCaptureOffsetVerifier::MINIMUM_OVERLAP_ROWS
        {
            return None;
        }

        let mut rows_with_content = 0usize;
        let mut informative_rows = 0usize;
        let mut matched_rows = 0usize;

        for row in &self.rows {
            if row.y >= upper {
                break;
            }
            if row.has_content {
                rows_with_content += 1;
            }
            if !row.is_informative {
                continue;
            }
            informative_rows += 1;

            let mut agreeing = 0usize;
            for (&col, &val) in row.columns.iter().zip(row.values.iter()) {
                let prev_val = self.previous.value(col, row.y + offset);
                if (val - prev_val).abs()
                    <= ScrollingCaptureOffsetVerifier::MAXIMUM_SAMPLE_DIFFERENCE
                {
                    agreeing += 1;
                }
            }
            if !row.columns.is_empty()
                && (agreeing as f64) / (row.columns.len() as f64)
                    >= ScrollingCaptureOffsetVerifier::MINIMUM_MATCHING_SAMPLE_FRACTION
            {
                matched_rows += 1;
            }
        }

        Some(Evidence {
            rows_with_content,
            informative_rows,
            matching_rows: matched_rows,
        })
    }

    /// Judges `offset` against the two frames the plan was built from.
    pub fn verify(&self, offset: usize) -> Verdict {
        let Some(evidence) = self.evidence(offset) else {
            return if offset > 0 {
                Verdict::NoEvidence
            } else {
                Verdict::Rejected
            };
        };

        if evidence.rows_with_content < ScrollingCaptureOffsetVerifier::MINIMUM_INFORMATIVE_ROWS {
            return Verdict::Blank;
        }
        if evidence.informative_rows < ScrollingCaptureOffsetVerifier::MINIMUM_INFORMATIVE_ROWS {
            return Verdict::NoEvidence;
        }
        if evidence.matching_fraction()
            >= ScrollingCaptureOffsetVerifier::MINIMUM_MATCHING_ROW_FRACTION
        {
            Verdict::Verified
        } else {
            Verdict::Rejected
        }
    }

    pub fn content_top(&self) -> usize {
        self.content_top
    }

    pub fn content_bottom(&self) -> usize {
        self.content_bottom
    }

    pub fn sampled_content_row_count(&self) -> usize {
        self.rows.len()
    }
}

/// Whole-overlap offset confirmation over contrasty, non-chrome content rows.
pub struct ScrollingCaptureOffsetVerifier;

impl ScrollingCaptureOffsetVerifier {
    pub const MAXIMUM_SAMPLE_DIFFERENCE: i32 = 24;
    pub const UNCHANGED_SAMPLE_DIFFERENCE: i32 = 6;
    pub const MINIMUM_MATCHING_SAMPLE_FRACTION: f64 = 0.8;
    pub const MINIMUM_OVERLAP_ROWS: usize = 16;
    pub const BACKGROUND_ROW_SPREAD: i32 = 12;
    pub const MINIMUM_INFORMATIVE_ROWS: usize = 4;
    pub const MINIMUM_MATCHING_ROW_FRACTION: f64 = 0.5;

    pub const ROW_SAMPLES: usize = 160;
    pub const COLUMN_SAMPLES: usize = 64;

    /// Minimum confirmed travel worth committing on a single confirmed run.
    pub const MINIMUM_CONFIRMED_DELTA: usize = 18;
    /// Maximum fractional deviation from `expected_delta` allowed during
    /// multi-run disambiguation (`15%`).
    pub const MULTI_RUN_TOLERANCE_PERCENT: usize = 15;

    /// Builds a once-per-frame-pair verification plan using the default `160x64`
    /// sample grid, masking out header, footer (including bottom fade), and static sides.
    #[allow(clippy::too_many_arguments)]
    pub fn plan<'a>(
        previous: &'a LumaPlane,
        current: &'a LumaPlane,
        header_height: usize,
        footer_height: usize,
        column_start: usize,
        column_end: Option<usize>,
    ) -> Option<Plan<'a>> {
        Self::plan_with_grid(
            previous,
            current,
            header_height,
            footer_height,
            column_start,
            column_end,
            Self::ROW_SAMPLES,
            Self::COLUMN_SAMPLES,
        )
    }

    /// Builds a verification plan with an explicit fade depth masked as extra footer.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_with_fade<'a>(
        previous: &'a LumaPlane,
        current: &'a LumaPlane,
        header_height: usize,
        footer_height: usize,
        fade_depth: usize,
        column_start: usize,
        column_end: Option<usize>,
    ) -> Option<Plan<'a>> {
        let usable = previous
            .height
            .saturating_sub(header_height + footer_height);
        let masked_footer = if fade_depth > 0 && usable > 0 {
            footer_height + fade_depth.min(usable / 3)
        } else {
            footer_height
        };
        Self::plan(
            previous,
            current,
            header_height,
            masked_footer,
            column_start,
            column_end,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan_with_grid<'a>(
        previous: &'a LumaPlane,
        current: &'a LumaPlane,
        header_height: usize,
        footer_height: usize,
        column_start: usize,
        column_end: Option<usize>,
        row_samples: usize,
        column_samples: usize,
    ) -> Option<Plan<'a>> {
        if previous.width != current.width || previous.height != current.height {
            return None;
        }

        let first_column = column_start;
        let last_column = column_end.unwrap_or(previous.width).min(previous.width);
        let column_span = last_column.saturating_sub(first_column);
        if column_span <= 1 {
            return None;
        }

        let content_top = header_height;
        let content_bottom = previous.height.saturating_sub(footer_height);
        if content_bottom.saturating_sub(content_top) < Self::MINIMUM_OVERLAP_ROWS {
            return None;
        }

        let row_step = ((content_bottom - content_top) / row_samples.max(1)).max(1);
        let column_step = (column_span / column_samples.max(1)).max(1);

        let mut rows = Vec::with_capacity((content_bottom - content_top) / row_step + 1);
        let mut row = content_top;
        while row < content_bottom {
            let mut columns = Vec::new();
            let mut values = Vec::new();
            let mut unchanged = 0usize;
            let mut minimum = 255i32;
            let mut maximum = 0i32;
            let mut vertical_change = 0i32;
            let mut samples = 0usize;
            let row_above = row.saturating_sub(1);

            let mut column = first_column;
            while column < last_column {
                let value = current.value(column, row);
                minimum = minimum.min(value);
                maximum = maximum.max(value);
                vertical_change =
                    vertical_change.max((value - current.value(column, row_above)).abs());
                samples += 1;

                let neighbour = current.value((column + column_step).min(last_column - 1), row);
                if (value - neighbour).abs() >= Self::BACKGROUND_ROW_SPREAD {
                    columns.push(column);
                    values.push(value);
                    if (value - previous.value(column, row)).abs()
                        <= Self::UNCHANGED_SAMPLE_DIFFERENCE
                    {
                        unchanged += 1;
                    }
                }
                column += column_step;
            }

            let spread = (maximum - minimum).max(vertical_change);
            if samples > 0 && spread >= Self::BACKGROUND_ROW_SPREAD {
                let stayed_put = columns.len() >= 2
                    && (unchanged as f64) / (columns.len() as f64)
                        >= Self::MINIMUM_MATCHING_SAMPLE_FRACTION;
                let is_informative = columns.len() >= 3 && !stayed_put;

                rows.push(PlanRow {
                    y: row,
                    columns: if is_informative { columns } else { Vec::new() },
                    values: if is_informative { values } else { Vec::new() },
                    has_content: true,
                    is_informative,
                });
            }

            row += row_step;
        }

        Some(Plan {
            previous,
            rows,
            content_top,
            content_bottom,
        })
    }

    pub fn verdict(
        previous: &LumaPlane,
        current: &LumaPlane,
        offset: usize,
        header_height: usize,
        footer_height: usize,
        column_start: usize,
        column_end: Option<usize>,
    ) -> Verdict {
        match Self::plan(
            previous,
            current,
            header_height,
            footer_height,
            column_start,
            column_end,
        ) {
            Some(plan) => plan.verify(offset),
            None => {
                let comparable = offset > 0
                    && previous.width == current.width
                    && previous.height == current.height;
                if comparable {
                    Verdict::NoEvidence
                } else {
                    Verdict::Rejected
                }
            }
        }
    }

    pub fn matches(
        previous: &LumaPlane,
        current: &LumaPlane,
        offset: usize,
        header_height: usize,
        footer_height: usize,
        column_start: usize,
        column_end: Option<usize>,
    ) -> bool {
        Self::verdict(
            previous,
            current,
            offset,
            header_height,
            footer_height,
            column_start,
            column_end,
        )
        .is_verified()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evidence(
        previous: &LumaPlane,
        current: &LumaPlane,
        offset: usize,
        header_height: usize,
        footer_height: usize,
        column_start: usize,
        column_end: Option<usize>,
        row_samples: usize,
        column_samples: usize,
    ) -> Option<Evidence> {
        Self::plan_with_grid(
            previous,
            current,
            header_height,
            footer_height,
            column_start,
            column_end,
            row_samples,
            column_samples,
        )?
        .evidence(offset)
    }

    /// Full 1px-resolution sweep over `min_delta..=max_delta` returning confirmed
    /// runs of contiguous (or within `merge_gap`) verified offsets.
    pub fn sweep_confirmed_runs<F>(
        min_delta: usize,
        max_delta: usize,
        merge_gap: usize,
        mut verdict_fn: F,
    ) -> Vec<Vec<usize>>
    where
        F: FnMut(usize) -> Verdict,
    {
        if min_delta > max_delta {
            return Vec::new();
        }
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for delta in min_delta..=max_delta {
            if verdict_fn(delta) == Verdict::Verified {
                if let Some(last) = runs.last_mut()
                    && let Some(&tail) = last.last()
                    && delta.saturating_sub(tail) <= merge_gap
                {
                    last.push(delta);
                    continue;
                }
                runs.push(vec![delta]);
            }
        }
        runs
    }

    /// Sweeps a precomputed `Plan` at 1px resolution over `min_delta..=max_delta`
    /// and returns confirmed runs.
    pub fn sweep_plan_runs(plan: &Plan<'_>, min_delta: usize, max_delta: usize) -> Vec<Vec<usize>> {
        let coarse_step = ((max_delta.saturating_sub(min_delta)) / 220).max(2);
        Self::sweep_confirmed_runs(min_delta, max_delta, coarse_step * 2, |d| plan.verify(d))
    }

    /// Sweeps `probes` (exact 1px offsets) and groups verified offsets into runs.
    pub fn collect_runs_from_probes<F>(
        probes: &BTreeSet<usize>,
        merge_gap: usize,
        mut verdict_fn: F,
    ) -> Vec<Vec<usize>>
    where
        F: FnMut(usize) -> Verdict,
    {
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for &delta in probes {
            if verdict_fn(delta) == Verdict::Verified {
                if let Some(last) = runs.last_mut()
                    && let Some(&tail) = last.last()
                    && delta.saturating_sub(tail) <= merge_gap
                {
                    last.push(delta);
                    continue;
                }
                runs.push(vec![delta]);
            }
        }
        runs
    }

    /// Selects the confirmed run center according to single-run partial travel
    /// (`>= 18px`) vs multi-run disambiguation (nearest within 15% of `expected_delta`).
    pub fn choose_run_center(
        runs: &[Vec<usize>],
        expectations: &[usize],
        requires_expected_travel: bool,
    ) -> Option<usize> {
        if runs.is_empty() {
            return None;
        }
        let centers: Vec<usize> = runs.iter().map(|r| r[r.len() / 2]).collect();

        if centers.len() == 1 {
            let only = centers[0];
            if (!requires_expected_travel || fits_any_expectation(only, expectations))
                && only >= Self::MINIMUM_CONFIRMED_DELTA
            {
                return Some(only);
            }
            // Also check multi-run tolerance if requires_expected_travel was true and it's within 15%
            if requires_expected_travel
                && expectations.iter().any(|&exp| {
                    only.abs_diff(exp) <= (exp * Self::MULTI_RUN_TOLERANCE_PERCENT / 100).max(16)
                })
                && only >= Self::MINIMUM_CONFIRMED_DELTA
            {
                return Some(only);
            }
            return None;
        }

        let distance_to_expectation = |center: usize| -> usize {
            expectations
                .iter()
                .map(|&exp| center.abs_diff(exp))
                .min()
                .unwrap_or(usize::MAX)
        };

        centers
            .into_iter()
            .filter(|&center| {
                center >= Self::MINIMUM_CONFIRMED_DELTA
                    && expectations.iter().any(|&exp| {
                        center.abs_diff(exp)
                            <= (exp * Self::MULTI_RUN_TOLERANCE_PERCENT / 100).max(16)
                    })
            })
            .min_by_key(|&center| distance_to_expectation(center))
    }

    /// Maximum consecutive blank rows allowed before signalling `likely_reached_boundary`
    /// (one viewport of content height).
    pub fn blank_crossing_limit(
        frame_height: usize,
        header_height: usize,
        footer_height: usize,
    ) -> usize {
        frame_height
            .saturating_sub(header_height + footer_height)
            .max(1)
    }
}

pub fn fits_any_expectation(delta_y: usize, expectations: &[usize]) -> bool {
    if expectations.is_empty() {
        return true;
    }
    expectations.iter().any(|&exp| {
        let min_ok = ScrollingCaptureOffsetVerifier::MINIMUM_CONFIRMED_DELTA
            .max(exp.saturating_sub(16.max(exp / 3)));
        delta_y <= exp.saturating_mul(2) && delta_y >= min_ok
    })
}
