use std::collections::HashMap;

use crate::edge_dimming::LumaPlane;

/// Heights in image pixels of fixed top/bottom chrome bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StickyEdges {
    pub top: usize,
    pub bottom: usize,
}

impl StickyEdges {
    pub const NONE: Self = Self { top: 0, bottom: 0 };

    pub fn new(top: usize, bottom: usize) -> Self {
        Self { top, bottom }
    }
}

/// Widths in image pixels of static leading/trailing side columns (e.g. a sidebar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StaticSides {
    pub leading: usize,
    pub trailing: usize,
}

impl StaticSides {
    pub const NONE: Self = Self {
        leading: 0,
        trailing: 0,
    };

    pub fn new(leading: usize, trailing: usize) -> Self {
        Self { leading, trailing }
    }
}

/// Single-pair and per-row/per-column chrome detector.
pub struct StickyEdgeDetector;

impl StickyEdgeDetector {
    /// Luma difference below which a pixel counts as unchanged.
    pub const SAME_ROW_TOLERANCE: i32 = 6;
    /// Share of a row's contrasty pixels that must stay put for the row to count as chrome.
    pub const CHROME_ROW_FRACTION: f64 = 0.4;
    /// Minimum local contrast along the tested axis.
    pub const CONTRAST_FLOOR: i32 = 12;
    /// Contrasty samples a row or column needs before it can be judged.
    pub const MINIMUM_CONTRASTY_SAMPLES: usize = 6;
    /// Non-chrome rows/columns tolerated inside a band before it ends.
    pub const MAXIMUM_GAP_ROWS: usize = 48;
    /// Share of a column's contrasty pixels that must stay put for the column to count as static.
    pub const STATIC_COLUMN_FRACTION: f64 = 0.6;
    /// Widest share of the frame either side band may claim.
    pub const MAXIMUM_SIDE_FRACTION: f64 = 0.45;
    /// Widest share of the frame height either header or footer band may claim.
    pub const DEFAULT_MAXIMUM_EDGE_FRACTION: f64 = 0.3;

    /// Single-pair estimate of fixed top/bottom bands. Only meaningful when the frames moved.
    pub fn detect(
        previous: &LumaPlane,
        current: &LumaPlane,
        column_start: usize,
        column_end: Option<usize>,
        maximum_fraction: f64,
    ) -> StickyEdges {
        let samples = Self::chrome_rows(
            previous,
            current,
            column_start,
            column_end,
            maximum_fraction,
        );
        if samples.is_empty() {
            return StickyEdges::NONE;
        }
        let mut accumulator = StickyEdgeAccumulator::new();
        for _ in 0..StickyEdgeAccumulator::MINIMUM_VOTES {
            accumulator.add(&samples);
        }
        accumulator.edges(previous.height, maximum_fraction)
    }

    /// Verdict per row of the candidate top and bottom regions (`true` = chrome,
    /// `false` = scrolled, absent = insufficient contrast).
    pub fn chrome_rows(
        previous: &LumaPlane,
        current: &LumaPlane,
        column_start: usize,
        column_end: Option<usize>,
        maximum_fraction: f64,
    ) -> HashMap<usize, bool> {
        if previous.width != current.width || previous.height != current.height {
            return HashMap::new();
        }
        let height = previous.height;
        let first_column = column_start;
        let last_column = column_end.unwrap_or(previous.width).min(previous.width);
        if last_column.saturating_sub(first_column) <= Self::MINIMUM_CONTRASTY_SAMPLES {
            return HashMap::new();
        }
        let limit = (height as f64 * maximum_fraction) as usize;
        let column_step = ((last_column - first_column) / 80).max(1);

        let is_chrome = |row: usize| -> Option<bool> {
            let mut contrasty = 0usize;
            let mut stayed = 0usize;
            let mut column = first_column;
            while column < last_column {
                let value = current.value(column, row);
                let neighbour = current.value((column + column_step).min(last_column - 1), row);
                if (value - neighbour).abs() >= Self::CONTRAST_FLOOR {
                    contrasty += 1;
                    if (value - previous.value(column, row)).abs() <= Self::SAME_ROW_TOLERANCE {
                        stayed += 1;
                    }
                }
                column += column_step;
            }
            if contrasty < Self::MINIMUM_CONTRASTY_SAMPLES {
                return None;
            }
            Some((stayed as f64) / (contrasty as f64) >= Self::CHROME_ROW_FRACTION)
        };

        let mut samples = HashMap::new();
        for row in 0..limit {
            if let Some(verdict) = is_chrome(row) {
                samples.insert(row, verdict);
            }
            let mirrored = height - 1 - row;
            if mirrored > row
                && let Some(verdict) = is_chrome(mirrored)
            {
                samples.insert(mirrored, verdict);
            }
        }
        samples
    }

    /// Single-pair estimate of static columns along the leading and trailing edges.
    pub fn detect_sides(
        previous: &LumaPlane,
        current: &LumaPlane,
        row_start: usize,
        row_end: usize,
    ) -> StaticSides {
        let samples = Self::static_columns(previous, current, row_start, row_end);
        if samples.is_empty() {
            return StaticSides::NONE;
        }
        let mut accumulator = StickyEdgeAccumulator::new();
        for _ in 0..StickyEdgeAccumulator::MINIMUM_VOTES {
            accumulator.add(&samples);
        }
        accumulator.sides(previous.width)
    }

    /// Verdict per column of the candidate leading and trailing regions.
    pub fn static_columns(
        previous: &LumaPlane,
        current: &LumaPlane,
        row_start: usize,
        row_end: usize,
    ) -> HashMap<usize, bool> {
        if previous.width != current.width || previous.height != current.height {
            return HashMap::new();
        }
        let width = previous.width;
        let first_row = row_start;
        let last_row = row_end.min(previous.height);
        if last_row.saturating_sub(first_row) <= Self::MINIMUM_CONTRASTY_SAMPLES {
            return HashMap::new();
        }
        let limit = (width as f64 * Self::MAXIMUM_SIDE_FRACTION) as usize;
        let row_step = ((last_row - first_row) / 80).max(1);

        let is_static = |column: usize| -> Option<bool> {
            let mut contrasty = 0usize;
            let mut stayed = 0usize;
            let mut row = first_row;
            while row < last_row {
                let value = current.value(column, row);
                let neighbour = current.value(column, (row + row_step).min(last_row - 1));
                if (value - neighbour).abs() >= Self::CONTRAST_FLOOR {
                    contrasty += 1;
                    if (value - previous.value(column, row)).abs() <= Self::SAME_ROW_TOLERANCE {
                        stayed += 1;
                    }
                }
                row += row_step;
            }
            if contrasty < Self::MINIMUM_CONTRASTY_SAMPLES {
                return None;
            }
            Some((stayed as f64) / (contrasty as f64) >= Self::STATIC_COLUMN_FRACTION)
        };

        let mut samples = HashMap::new();
        for column in 0..limit {
            if let Some(verdict) = is_static(column) {
                samples.insert(column, verdict);
            }
            let mirrored = width - 1 - column;
            if mirrored > column
                && let Some(verdict) = is_static(mirrored)
            {
                samples.insert(mirrored, verdict);
            }
        }
        samples
    }
}

/// Accumulates per-row or per-column chrome votes across moving frame pairs.
#[derive(Debug, Clone, Default)]
pub struct StickyEdgeAccumulator {
    judged: HashMap<usize, usize>,
    chrome: HashMap<usize, usize>,
    rounds: usize,
}

impl StickyEdgeAccumulator {
    /// Pairs a row or column must be judged in before its votes are trusted.
    pub const MINIMUM_VOTES: usize = 3;
    /// Share of judgements that must say chrome/static.
    pub const CHROME_VOTE_FRACTION: f64 = 0.5;
    /// Minimum margin added to any detected band.
    pub const BAND_MARGIN: usize = 16;
    /// Proportional margin added to taller bands.
    pub const BAND_MARGIN_FRACTION: f64 = 0.25;
    /// Consecutive unjudged rows/columns allowed before ending a band.
    pub const MAXIMUM_UNKNOWN_RUN: usize = 24;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn rounds(&self) -> usize {
        self.rounds
    }

    pub fn add(&mut self, samples: &HashMap<usize, bool>) {
        if samples.is_empty() {
            return;
        }
        self.rounds += 1;
        for (&idx, &is_chrome) in samples {
            *self.judged.entry(idx).or_insert(0) += 1;
            if is_chrome {
                *self.chrome.entry(idx).or_insert(0) += 1;
            }
        }
    }

    pub fn edges(&self, frame_height: usize, maximum_fraction: f64) -> StickyEdges {
        let (top, bottom) = self.band_depths(frame_height, maximum_fraction, 0.5);
        StickyEdges::new(top, bottom)
    }

    pub fn sides(&self, frame_width: usize) -> StaticSides {
        let (leading, trailing) =
            self.band_depths(frame_width, StickyEdgeDetector::MAXIMUM_SIDE_FRACTION, 0.7);
        StaticSides::new(leading, trailing)
    }

    fn band_depths(
        &self,
        length: usize,
        maximum_fraction: f64,
        maximum_total_fraction: f64,
    ) -> (usize, usize) {
        if length == 0 {
            return (0, 0);
        }
        let limit = (length as f64 * maximum_fraction) as usize;

        let settled = |idx: usize| -> Option<bool> {
            let total = *self.judged.get(&idx)?;
            if total < Self::MINIMUM_VOTES {
                return None;
            }
            let yes = *self.chrome.get(&idx).unwrap_or(&0);
            Some((yes as f64) / (total as f64) >= Self::CHROME_VOTE_FRACTION)
        };

        let band_depth = |indices: Vec<usize>| -> usize {
            let mut depth = 0usize;
            let mut gap = 0usize;
            let mut unknown = 0usize;
            for (pos, idx) in indices.into_iter().enumerate() {
                match settled(idx) {
                    Some(true) => {
                        depth = pos + 1;
                        gap = 0;
                        unknown = 0;
                    }
                    Some(false) => {
                        gap += 1;
                        unknown = 0;
                        if gap > StickyEdgeDetector::MAXIMUM_GAP_ROWS {
                            return depth;
                        }
                    }
                    None => {
                        unknown += 1;
                        if unknown > Self::MAXIMUM_UNKNOWN_RUN {
                            return depth;
                        }
                    }
                }
            }
            depth
        };

        let padded = |depth: usize| -> usize {
            if depth == 0 {
                return 0;
            }
            let margin =
                Self::BAND_MARGIN.max((depth as f64 * Self::BAND_MARGIN_FRACTION) as usize);
            (depth + margin).min(limit)
        };

        let top = padded(band_depth((0..limit).collect()));
        let bottom = padded(band_depth((0..limit).map(|i| length - 1 - i).collect()));
        if ((top + bottom) as f64) >= (length as f64 * maximum_total_fraction) {
            return (0, 0);
        }
        (top, bottom)
    }
}

/// Manages sticky header/footer and static sidebar voting across a capture session.
///
/// Static side columns are voted on FIRST (`>= 60%` contrasty pixels unchanged,
/// capped at `45%` width per side), and top/bottom header/footer rows are voted
/// on ONLY between the detected side bands (`>= 40%` contrasty pixels unchanged,
/// capped at `30%` height each), freezing after 8 moving voting rounds (`delta_y >= 8`).
#[derive(Debug, Clone, Default)]
pub struct ScrollingCaptureStickyEdges {
    chrome_votes: StickyEdgeAccumulator,
    side_votes: StickyEdgeAccumulator,
    edges: StickyEdges,
    sides: StaticSides,
}

impl ScrollingCaptureStickyEdges {
    /// Voting rounds after which chrome and side bands freeze.
    pub const SETTLED_ROUNDS: usize = 8;
    /// Minimum scroll delta (in pixels) needed for a pair to cast chrome/side votes.
    pub const MINIMUM_MEASUREMENT_DELTA: usize = 8;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn edges(&self) -> StickyEdges {
        self.edges
    }

    pub fn sides(&self) -> StaticSides {
        self.sides
    }

    pub fn top(&self) -> usize {
        self.edges.top
    }

    pub fn bottom(&self) -> usize {
        self.edges.bottom
    }

    pub fn leading(&self) -> usize {
        self.sides.leading
    }

    pub fn trailing(&self) -> usize {
        self.sides.trailing
    }

    pub fn chrome_rounds(&self) -> usize {
        self.chrome_votes.rounds()
    }

    pub fn side_rounds(&self) -> usize {
        self.side_votes.rounds()
    }

    pub fn chrome_has_settled(&self) -> bool {
        self.chrome_votes.rounds() >= Self::SETTLED_ROUNDS
    }

    pub fn sides_have_settled(&self) -> bool {
        self.side_votes.rounds() >= Self::SETTLED_ROUNDS
    }

    /// Estimates static side columns for the current pair before votes settle,
    /// using the already-known header/footer bounds.
    pub fn infer_pair_sides(&self, previous: &LumaPlane, current: &LumaPlane) -> StaticSides {
        if self.sides_have_settled() {
            StaticSides::new(self.sides.leading, self.sides.trailing)
        } else {
            let pair_sides = StickyEdgeDetector::detect_sides(
                previous,
                current,
                self.edges.top,
                current.height.saturating_sub(self.edges.bottom),
            );
            StaticSides::new(
                self.sides.leading.max(pair_sides.leading),
                self.sides.trailing.max(pair_sides.trailing),
            )
        }
    }

    /// Casts sticky header/footer votes between `(column_start..column_end)`,
    /// then casts static side votes between the resulting header/footer bounds,
    /// updating the monotonic latched bands.
    pub fn vote_on_pair(
        &mut self,
        previous: &LumaPlane,
        current: &LumaPlane,
        delta_y: usize,
        inferred_sides: StaticSides,
    ) -> (StickyEdges, StaticSides) {
        let col_start = inferred_sides.leading;
        let col_end = current.width.saturating_sub(inferred_sides.trailing);

        if !self.chrome_has_settled() && delta_y >= Self::MINIMUM_MEASUREMENT_DELTA {
            let samples = StickyEdgeDetector::chrome_rows(
                previous,
                current,
                col_start,
                Some(col_end),
                StickyEdgeDetector::DEFAULT_MAXIMUM_EDGE_FRACTION,
            );
            self.chrome_votes.add(&samples);
        }
        let voted_edges = self.chrome_votes.edges(
            current.height,
            StickyEdgeDetector::DEFAULT_MAXIMUM_EDGE_FRACTION,
        );

        let row_start = self.edges.top.max(voted_edges.top);
        let row_end = current
            .height
            .saturating_sub(self.edges.bottom.max(voted_edges.bottom));

        if !self.sides_have_settled() && delta_y >= Self::MINIMUM_MEASUREMENT_DELTA {
            let side_samples =
                StickyEdgeDetector::static_columns(previous, current, row_start, row_end);
            self.side_votes.add(&side_samples);
        }
        let voted_sides = self.side_votes.sides(current.width);

        self.edges.top = self.edges.top.max(voted_edges.top);
        self.edges.bottom = self.edges.bottom.max(voted_edges.bottom);
        self.sides.leading = self
            .sides
            .leading
            .max(inferred_sides.leading)
            .max(voted_sides.leading);
        self.sides.trailing = self
            .sides
            .trailing
            .max(inferred_sides.trailing)
            .max(voted_sides.trailing);

        (self.edges, self.sides)
    }

    pub fn reset(&mut self) {
        self.chrome_votes = StickyEdgeAccumulator::new();
        self.side_votes = StickyEdgeAccumulator::new();
        self.edges = StickyEdges::NONE;
        self.sides = StaticSides::NONE;
    }
}
