use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn distance_to(self, other: Self) -> f64 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }

    pub fn offset(self, dx: f64, dy: f64) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
        }
    }

    pub fn clamped_unit(self) -> Self {
        Self {
            x: self.x.clamp(0.0, 1.0),
            y: self.y.clamp(0.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

impl Size {
    pub const ZERO: Self = Self {
        width: 0.0,
        height: 0.0,
    };

    pub fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }

    pub fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn area(self) -> f64 {
        (self.width.max(0.0)) * (self.height.max(0.0))
    }
}

/// Global top-left origin rectangle unless specified otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn from_points(a: Point, b: Point) -> Self {
        let min_x = a.x.min(b.x);
        let min_y = a.y.min(b.y);
        let max_x = a.x.max(b.x);
        let max_y = a.y.max(b.y);
        Self {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
        }
    }

    pub fn min_x(self) -> f64 {
        self.x
    }

    pub fn min_y(self) -> f64 {
        self.y
    }

    pub fn max_x(self) -> f64 {
        self.x + self.width
    }

    pub fn max_y(self) -> f64 {
        self.y + self.height
    }

    pub fn center(self) -> Point {
        Point {
            x: self.x + self.width * 0.5,
            y: self.y + self.height * 0.5,
        }
    }

    pub fn origin(self) -> Point {
        Point {
            x: self.x,
            y: self.y,
        }
    }

    pub fn size(self) -> Size {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    pub fn contains_point(self, p: Point) -> bool {
        p.x >= self.x && p.x <= self.max_x() && p.y >= self.y && p.y <= self.max_y()
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let ix0 = self.min_x().max(other.min_x());
        let iy0 = self.min_y().max(other.min_y());
        let ix1 = self.max_x().min(other.max_x());
        let iy1 = self.max_y().min(other.max_y());
        if ix1 > ix0 && iy1 > iy0 {
            Some(Self::new(ix0, iy0, ix1 - ix0, iy1 - iy0))
        } else {
            None
        }
    }

    pub fn union(self, other: Self) -> Self {
        if self.width <= 0.0 || self.height <= 0.0 {
            return other;
        }
        if other.width <= 0.0 || other.height <= 0.0 {
            return self;
        }
        let x0 = self.min_x().min(other.min_x());
        let y0 = self.min_y().min(other.min_y());
        let x1 = self.max_x().max(other.max_x());
        let y1 = self.max_y().max(other.max_y());
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn inset(self, dx: f64, dy: f64) -> Self {
        Self::new(
            self.x + dx,
            self.y + dy,
            (self.width - 2.0 * dx).max(0.0),
            (self.height - 2.0 * dy).max(0.0),
        )
    }

    pub fn standardized(self) -> Self {
        let x = if self.width < 0.0 {
            self.x + self.width
        } else {
            self.x
        };
        let y = if self.height < 0.0 {
            self.y + self.height
        } else {
            self.y
        };
        Self::new(x, y, self.width.abs(), self.height.abs())
    }

    pub fn clamped_inside(self, bounds: Self) -> Self {
        let width = self.width.min(bounds.width).max(0.0);
        let height = self.height.min(bounds.height).max(0.0);
        let x = self
            .x
            .clamp(bounds.min_x(), (bounds.max_x() - width).max(bounds.min_x()));
        let y = self.y.clamp(
            bounds.min_y(),
            (bounds.max_y() - height).max(bounds.min_y()),
        );
        Self::new(x, y, width, height)
    }

    /// Ensures width & height are floored to even positive integers (for H.264/HEVC).
    pub fn even_pixel_dimensions(self) -> (u32, u32) {
        let w = ((self.width.round().max(2.0) as u32) / 2) * 2;
        let h = ((self.height.round().max(2.0) as u32) / 2) * 2;
        (w.max(2), h.max(2))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub frame: Rect,
    pub work_area: Rect,
    pub scale: f64,
    pub is_main: bool,
    pub refresh_hz: f64,
}

impl DisplayInfo {
    /// Picks the display with the largest intersection area with `selection`.
    pub fn primary_for_rect(displays: &[Self], selection: Rect) -> Option<&Self> {
        displays
            .iter()
            .filter_map(|d| {
                d.frame
                    .intersection(selection)
                    .map(|inter| (d, inter.size().area()))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(d, _)| d)
    }

    /// Returns all displays whose frames intersect `selection`.
    pub fn intersecting(displays: &[Self], selection: Rect) -> Vec<&Self> {
        displays
            .iter()
            .filter(|d| d.frame.intersection(selection).is_some())
            .collect()
    }

    /// Checks whether `selection` is completely covered by the geometric union of `displays`
    /// without double-counting overlapping monitor regions.
    pub fn is_rect_fully_on_screen(displays: &[Self], selection: Rect) -> bool {
        if selection.width <= 0.0 || selection.height <= 0.0 {
            return false;
        }
        let clipped: Vec<Rect> = displays
            .iter()
            .filter_map(|d| d.frame.intersection(selection))
            .collect();
        if clipped.is_empty() {
            return false;
        }
        let mut xs: Vec<f64> = Vec::with_capacity(clipped.len() * 2);
        for r in &clipped {
            xs.push(r.min_x());
            xs.push(r.max_x());
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        xs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);

        let mut covered_area = 0.0;
        for win in xs.windows(2) {
            let x0 = win[0];
            let x1 = win[1];
            let mid_x = (x0 + x1) * 0.5;
            let dx = x1 - x0;
            if dx <= 0.0 {
                continue;
            }
            let mut y_intervals: Vec<(f64, f64)> = clipped
                .iter()
                .filter(|r| r.min_x() <= mid_x && mid_x <= r.max_x())
                .map(|r| (r.min_y(), r.max_y()))
                .collect();
            if y_intervals.is_empty() {
                continue;
            }
            y_intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut cur = y_intervals[0];
            let mut y_cov = 0.0;
            for iv in y_intervals.into_iter().skip(1) {
                if iv.0 <= cur.1 {
                    cur.1 = cur.1.max(iv.1);
                } else {
                    y_cov += cur.1 - cur.0;
                    cur = iv;
                }
            }
            y_cov += cur.1 - cur.0;
            covered_area += dx * y_cov;
        }
        covered_area + 1.0 >= selection.size().area()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_display_primary_selection_uses_largest_overlap() {
        let d1 = DisplayInfo {
            id: 1,
            name: "HDMI-1".into(),
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            work_area: Rect::new(0.0, 32.0, 1920.0, 1048.0),
            scale: 1.0,
            is_main: true,
            refresh_hz: 60.0,
        };
        let d2 = DisplayInfo {
            id: 2,
            name: "DP-1".into(),
            frame: Rect::new(1920.0, 0.0, 2560.0, 1440.0),
            work_area: Rect::new(1920.0, 32.0, 2560.0, 1408.0),
            scale: 2.0,
            is_main: false,
            refresh_hz: 144.0,
        };
        let list = [d1, d2];
        let sel = Rect::new(1800.0, 100.0, 600.0, 400.0);
        let winner = DisplayInfo::primary_for_rect(&list, sel).unwrap();
        assert_eq!(winner.id, 2);
        assert!(DisplayInfo::is_rect_fully_on_screen(&list, sel));

        // Overlapping duplicate displays must NOT satisfy a selection sticking past their union.
        let overlap_d = [
            DisplayInfo {
                id: 1,
                name: "A".into(),
                frame: Rect::new(0.0, 0.0, 1000.0, 1000.0),
                work_area: Rect::new(0.0, 0.0, 1000.0, 1000.0),
                scale: 1.0,
                is_main: true,
                refresh_hz: 60.0,
            },
            DisplayInfo {
                id: 2,
                name: "B".into(),
                frame: Rect::new(0.0, 0.0, 1000.0, 1000.0),
                work_area: Rect::new(0.0, 0.0, 1000.0, 1000.0),
                scale: 1.0,
                is_main: false,
                refresh_hz: 60.0,
            },
        ];
        assert!(!DisplayInfo::is_rect_fully_on_screen(
            &overlap_d,
            Rect::new(200.0, 200.0, 1000.0, 600.0),
        ));
    }
}
