//! Accuracy benchmark across synthetic 1x and 2x UI scenes.
//!
//! Generates realistic UI compositions (buttons, cards with drop shadows, anti-aliased rounded
//! rectangles, linear gradients, and noisy backgrounds) and verifies >= 95% accuracy within 1 px
//! across span and box-snap probes.

use snapshotty_measure::{
    MeasureAxis, MeasureEdgeScanner, MeasurePixel, MeasurePixelRect, MeasureRaster,
};

struct Canvas {
    width: i32,
    height: i32,
    buf: Vec<[f64; 3]>,
}

impl Canvas {
    fn new(width: i32, height: i32, bg: [f64; 3]) -> Self {
        Self {
            width,
            height,
            buf: vec![bg; (width as usize) * (height as usize)],
        }
    }

    fn fill_gradient_v(&mut self, top: [f64; 3], bottom: [f64; 3]) {
        let denom = (self.height - 1).max(1) as f64;
        for y in 0..self.height {
            let t = (y as f64) / denom;
            let color = [
                lerp(top[0], bottom[0], t),
                lerp(top[1], bottom[1], t),
                lerp(top[2], bottom[2], t),
            ];
            for x in 0..self.width {
                self.buf[(y as usize) * (self.width as usize) + (x as usize)] = color;
            }
        }
    }

    fn fill_gradient_h(&mut self, left: [f64; 3], right: [f64; 3]) {
        let denom = (self.width - 1).max(1) as f64;
        for y in 0..self.height {
            for x in 0..self.width {
                let t = (x as f64) / denom;
                self.buf[(y as usize) * (self.width as usize) + (x as usize)] = [
                    lerp(left[0], right[0], t),
                    lerp(left[1], right[1], t),
                    lerp(left[2], right[2], t),
                ];
            }
        }
    }

    fn add_noise(&mut self, seed: u64, amplitude: i32) {
        let mut state = seed;
        let span = (2 * amplitude + 1) as u64;
        for px in &mut self.buf {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let n = ((state >> 33) % span) as i32 - amplitude;
            let delta = f64::from(n);
            px[0] = (px[0] + delta).clamp(0.0, 255.0);
            px[1] = (px[1] + delta).clamp(0.0, 255.0);
            px[2] = (px[2] + delta).clamp(0.0, 255.0);
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, color: [f64; 3], alpha: f64) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || alpha <= 0.0 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let dst = self.buf[idx];
        self.buf[idx] = [
            lerp(dst[0], color[0], a),
            lerp(dst[1], color[1], a),
            lerp(dst[2], color[2], a),
        ];
    }

    /// Draws an anti-aliased rounded rectangle using exact pixel-center signed distance.
    /// `x0..x1`, `y0..y1` are continuous edges in pixel coordinates (width = `x1 - x0`).
    fn draw_rounded_rect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        radius: f64,
        color: [f64; 3],
    ) {
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = 0.5 * (x1 - x0);
        let hy = 0.5 * (y1 - y0);
        let r = radius.min(hx).min(hy).max(0.0);

        let min_x = (x0.floor() as i32 - 2).max(0);
        let max_x = (x1.ceil() as i32 + 2).min(self.width - 1);
        let min_y = (y0.floor() as i32 - 2).max(0);
        let max_y = (y1.ceil() as i32 + 2).min(self.height - 1);

        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let px = (x as f64) + 0.5;
                let py = (y as f64) + 0.5;
                let dist = sd_rounded_box(px - cx, py - cy, hx, hy, r);
                let coverage = (0.5 - dist).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend_pixel(x, y, color, coverage);
                }
            }
        }
    }

    /// Draws a smooth drop shadow behind a rounded rectangle before drawing the card on top.
    fn draw_drop_shadow(
        &mut self,
        rect: [f64; 4],
        radius: f64,
        offset_y: f64,
        blur_radius: f64,
        max_alpha: f64,
    ) {
        let [x0, y0, x1, y1] = rect;
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1) + offset_y;
        let hx = 0.5 * (x1 - x0);
        let hy = 0.5 * (y1 - y0);
        let r = radius.min(hx).min(hy).max(0.0);
        let pad = blur_radius.ceil() as i32 + 2;

        let min_x = (x0.floor() as i32 - pad).max(0);
        let max_x = (x1.ceil() as i32 + pad).min(self.width - 1);
        let min_y = ((y0 + offset_y).floor() as i32 - pad).max(0);
        let max_y = ((y1 + offset_y).ceil() as i32 + pad).min(self.height - 1);

        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let px = (x as f64) + 0.5;
                let py = (y as f64) + 0.5;
                let dist = sd_rounded_box(px - cx, py - cy, hx, hy, r);
                if dist <= 0.0 {
                    self.blend_pixel(x, y, [0.0, 0.0, 0.0], max_alpha);
                } else if dist < blur_radius {
                    // Smoothstep falloff mimics Gaussian blur tails.
                    let t = 1.0 - (dist / blur_radius);
                    let falloff = t * t * (3.0 - 2.0 * t);
                    self.blend_pixel(x, y, [0.0, 0.0, 0.0], max_alpha * falloff);
                }
            }
        }
    }

    fn draw_sharp_rect(&mut self, rect: MeasurePixelRect, color: [f64; 3]) {
        for y in rect.min_y.max(0)..=rect.max_y.min(self.height - 1) {
            for x in rect.min_x.max(0)..=rect.max_x.min(self.width - 1) {
                self.buf[(y as usize) * (self.width as usize) + (x as usize)] = color;
            }
        }
    }

    fn draw_bordered_rect(
        &mut self,
        rect: MeasurePixelRect,
        fill: [f64; 3],
        border: [f64; 3],
        border_px: i32,
    ) {
        self.draw_sharp_rect(rect, border);
        let inner = MeasurePixelRect::new(
            rect.min_x + border_px,
            rect.min_y + border_px,
            rect.max_x - border_px,
            rect.max_y - border_px,
        );
        if inner.min_x <= inner.max_x && inner.min_y <= inner.max_y {
            self.draw_sharp_rect(inner, fill);
        }
    }

    fn to_raster(&self) -> MeasureRaster {
        let mut bytes = vec![255u8; (self.width as usize) * (self.height as usize) * 4];
        for (i, px) in self.buf.iter().enumerate() {
            let offset = i * 4;
            bytes[offset] = px[0].round().clamp(0.0, 255.0) as u8;
            bytes[offset + 1] = px[1].round().clamp(0.0, 255.0) as u8;
            bytes[offset + 2] = px[2].round().clamp(0.0, 255.0) as u8;
            bytes[offset + 3] = 255;
        }
        MeasureRaster::from_raw_rgba(self.width, self.height, bytes).unwrap()
    }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn sd_rounded_box(px: f64, py: f64, hx: f64, hy: f64, r: f64) -> f64 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

#[derive(Default)]
struct ProbeStats {
    total: usize,
    hits: usize,
}

impl ProbeStats {
    fn record(&mut self, ok: bool) {
        self.total += 1;
        if ok {
            self.hits += 1;
        }
    }

    fn accuracy(&self) -> f64 {
        if self.total == 0 {
            100.0
        } else {
            (self.hits as f64) * 100.0 / (self.total as f64)
        }
    }

    fn merge(&mut self, other: &Self) {
        self.total += other.total;
        self.hits += other.hits;
    }
}

fn check_span(
    stats: &mut ProbeStats,
    raster: &MeasureRaster,
    origin: MeasurePixel,
    axis: MeasureAxis,
    expected: [Option<i32>; 4],
) {
    let [expected_left, expected_right, expected_top, expected_bottom] = expected;
    let span =
        MeasureEdgeScanner::span(raster, origin, axis, MeasureEdgeScanner::DEFAULT_TOLERANCE);
    let mut ok = true;
    if let Some(el) = expected_left {
        ok &= (span.left - el).abs() <= 1;
    }
    if let Some(er) = expected_right {
        ok &= (span.right - er).abs() <= 1;
    }
    if let Some(et) = expected_top {
        ok &= (span.top - et).abs() <= 1;
    }
    if let Some(eb) = expected_bottom {
        ok &= (span.bottom - eb).abs() <= 1;
    }
    stats.record(ok);
}

fn check_snap(
    stats: &mut ProbeStats,
    raster: &MeasureRaster,
    drag: MeasurePixelRect,
    expected: MeasurePixelRect,
) {
    let snapped = MeasureEdgeScanner::snap(drag, raster, MeasureEdgeScanner::DEFAULT_TOLERANCE);
    let ok = (snapped.min_x - expected.min_x).abs() <= 1
        && (snapped.max_x - expected.max_x).abs() <= 1
        && (snapped.min_y - expected.min_y).abs() <= 1
        && (snapped.max_y - expected.max_y).abs() <= 1;
    stats.record(ok);
}

fn run_buttons_scene(scale: i32) -> ProbeStats {
    let mut stats = ProbeStats::default();
    let w = 400 * scale;
    let h = 240 * scale;
    let mut canvas = Canvas::new(w, h, [242.0, 243.0, 246.0]);

    // Primary button (rounded, AA)
    let btn1 = MeasurePixelRect::new(
        40 * scale,
        40 * scale,
        159 * scale + (scale - 1),
        79 * scale + (scale - 1),
    );
    canvas.draw_rounded_rect(
        f64::from(btn1.min_x),
        f64::from(btn1.min_y),
        f64::from(btn1.max_x + 1),
        f64::from(btn1.max_y + 1),
        6.0 * f64::from(scale),
        [37.0, 99.0, 235.0],
    );

    // Secondary bordered button (sharp)
    let btn2 = MeasurePixelRect::new(
        180 * scale,
        40 * scale,
        299 * scale + (scale - 1),
        79 * scale + (scale - 1),
    );
    canvas.draw_bordered_rect(btn2, [255.0, 255.0, 255.0], [203.0, 213.0, 225.0], scale);

    // Dark panel with low-contrast chip (delta 5)
    let panel = MeasurePixelRect::new(30 * scale, 110 * scale, 369 * scale, 219 * scale);
    canvas.draw_sharp_rect(panel, [34.0, 36.0, 40.0]);
    let chip = MeasurePixelRect::new(60 * scale, 135 * scale, 179 * scale, 174 * scale);
    canvas.draw_sharp_rect(chip, [40.0, 42.0, 46.0]);

    let raster = canvas.to_raster();

    // Probe inside primary button (midline away from corner radius)
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(100 * scale, 60 * scale),
        MeasureAxis::Both,
        [
            Some(btn1.min_x),
            Some(btn1.max_x),
            Some(btn1.min_y),
            Some(btn1.max_y),
        ],
    );
    // Gap between primary and secondary button
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(170 * scale, 60 * scale),
        MeasureAxis::Horizontal,
        [Some(btn1.max_x + 1), Some(btn2.min_x - 1), None, None],
    );
    // Inside secondary button interior
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(240 * scale, 60 * scale),
        MeasureAxis::Both,
        [
            Some(btn2.min_x + scale),
            Some(btn2.max_x - scale),
            Some(btn2.min_y + scale),
            Some(btn2.max_y - scale),
        ],
    );
    // Low-contrast chip on dark panel
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(120 * scale, 155 * scale),
        MeasureAxis::Both,
        [
            Some(chip.min_x),
            Some(chip.max_x),
            Some(chip.min_y),
            Some(chip.max_y),
        ],
    );

    // Box-snap probes
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            btn1.min_x - 12 * scale,
            btn1.min_y - 12 * scale,
            btn1.max_x + 10 * scale,
            btn1.max_y + 12 * scale,
        ),
        btn1,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            btn2.min_x - 10 * scale,
            btn2.min_y - 10 * scale,
            btn2.max_x + 10 * scale,
            btn2.max_y + 10 * scale,
        ),
        btn2,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            chip.min_x - 12 * scale,
            chip.min_y - 12 * scale,
            chip.max_x + 15 * scale,
            chip.max_y + 15 * scale,
        ),
        chip,
    );

    stats
}

fn run_shadow_cards_scene(scale: i32) -> ProbeStats {
    let mut stats = ProbeStats::default();
    let w = 440 * scale;
    let h = 300 * scale;
    let mut canvas = Canvas::new(w, h, [238.0, 240.0, 244.0]);

    let card1 = MeasurePixelRect::new(50 * scale, 45 * scale, 199 * scale, 224 * scale);
    let card2 = MeasurePixelRect::new(240 * scale, 45 * scale, 389 * scale, 224 * scale);

    for card in [card1, card2] {
        canvas.draw_drop_shadow(
            [
                f64::from(card.min_x),
                f64::from(card.min_y),
                f64::from(card.max_x + 1),
                f64::from(card.max_y + 1),
            ],
            8.0 * f64::from(scale),
            4.0 * f64::from(scale),
            16.0 * f64::from(scale),
            0.22,
        );
        canvas.draw_rounded_rect(
            f64::from(card.min_x),
            f64::from(card.min_y),
            f64::from(card.max_x + 1),
            f64::from(card.max_y + 1),
            8.0 * f64::from(scale),
            [255.0, 255.0, 255.0],
        );
    }

    let raster = canvas.to_raster();

    // Gap from left canvas edge to card1 across its shadow
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(15 * scale, 130 * scale),
        MeasureAxis::Horizontal,
        [Some(0), Some(card1.min_x - 1), None, None],
    );
    // Gap between card1 and card2 across overlapping shadows
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(220 * scale, 130 * scale),
        MeasureAxis::Horizontal,
        [Some(card1.max_x + 1), Some(card2.min_x - 1), None, None],
    );
    // Vertical gap from bottom canvas edge up through bottom drop shadow to card1
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(125 * scale, 275 * scale),
        MeasureAxis::Vertical,
        [None, None, Some(card1.max_y + 1), Some(h - 1)],
    );
    // Inside card1
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(125 * scale, 130 * scale),
        MeasureAxis::Both,
        [
            Some(card1.min_x),
            Some(card1.max_x),
            Some(card1.min_y),
            Some(card1.max_y),
        ],
    );
    // Box-snap over card1 including its entire shadow halo
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            card1.min_x - 24 * scale,
            card1.min_y - 20 * scale,
            card1.max_x + 24 * scale,
            card1.max_y + 28 * scale,
        ),
        card1,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            card2.min_x - 18 * scale,
            card2.min_y - 18 * scale,
            card2.max_x + 24 * scale,
            card2.max_y + 28 * scale,
        ),
        card2,
    );

    stats
}

fn run_aa_rounded_rects_scene(scale: i32) -> ProbeStats {
    let mut stats = ProbeStats::default();
    let w = 360 * scale;
    let h = 240 * scale;
    let mut canvas = Canvas::new(w, h, [250.0, 250.0, 252.0]);

    // Subpixel fractional edges (0.25 / 0.75) and varying corner radii
    let r1_x0 = (40 * scale) as f64 + 0.25;
    let r1_x1 = (150 * scale) as f64 + 0.75;
    let r1_y0 = (35 * scale) as f64 + 0.25;
    let r1_y1 = (105 * scale) as f64 + 0.75;
    canvas.draw_rounded_rect(
        r1_x0,
        r1_y0,
        r1_x1,
        r1_y1,
        12.0 * f64::from(scale),
        [24.0, 24.0, 27.0],
    );

    let r2_x0 = (190 * scale) as f64 + 0.75;
    let r2_x1 = (310 * scale) as f64 + 0.25;
    let r2_y0 = (40 * scale) as f64;
    let r2_y1 = (120 * scale) as f64;
    canvas.draw_rounded_rect(
        r2_x0,
        r2_y0,
        r2_x1,
        r2_y1,
        16.0 * f64::from(scale),
        [16.0, 185.0, 129.0],
    );

    // Pill button (radius = half height)
    let pill_x0 = (60 * scale) as f64;
    let pill_x1 = (260 * scale) as f64;
    let pill_y0 = (150 * scale) as f64;
    let pill_y1 = (194 * scale) as f64;
    canvas.draw_rounded_rect(
        pill_x0,
        pill_y0,
        pill_x1,
        pill_y1,
        22.0 * f64::from(scale),
        [99.0, 102.0, 241.0],
    );

    let raster = canvas.to_raster();

    let expected_r1 = MeasurePixelRect::new(
        r1_x0.round() as i32,
        r1_y0.round() as i32,
        r1_x1.round() as i32 - 1,
        r1_y1.round() as i32 - 1,
    );
    let expected_r2 = MeasurePixelRect::new(
        r2_x0.round() as i32,
        r2_y0.round() as i32,
        r2_x1.round() as i32 - 1,
        r2_y1.round() as i32 - 1,
    );
    let expected_pill = MeasurePixelRect::new(
        pill_x0.round() as i32,
        pill_y0.round() as i32,
        pill_x1.round() as i32 - 1,
        pill_y1.round() as i32 - 1,
    );

    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(95 * scale, 70 * scale),
        MeasureAxis::Both,
        [
            Some(expected_r1.min_x),
            Some(expected_r1.max_x),
            Some(expected_r1.min_y),
            Some(expected_r1.max_y),
        ],
    );
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(250 * scale, 80 * scale),
        MeasureAxis::Both,
        [
            Some(expected_r2.min_x),
            Some(expected_r2.max_x),
            Some(expected_r2.min_y),
            Some(expected_r2.max_y),
        ],
    );
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(160 * scale, 172 * scale),
        MeasureAxis::Both,
        [
            Some(expected_pill.min_x),
            Some(expected_pill.max_x),
            Some(expected_pill.min_y),
            Some(expected_pill.max_y),
        ],
    );

    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            expected_r1.min_x - 10 * scale,
            expected_r1.min_y - 10 * scale,
            expected_r1.max_x + 10 * scale,
            expected_r1.max_y + 10 * scale,
        ),
        expected_r1,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            expected_r2.min_x - 10 * scale,
            expected_r2.min_y - 10 * scale,
            expected_r2.max_x + 10 * scale,
            expected_r2.max_y + 10 * scale,
        ),
        expected_r2,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            expected_pill.min_x - 12 * scale,
            expected_pill.min_y - 12 * scale,
            expected_pill.max_x + 12 * scale,
            expected_pill.max_y + 12 * scale,
        ),
        expected_pill,
    );

    stats
}

fn run_gradient_scene(scale: i32) -> ProbeStats {
    let mut stats = ProbeStats::default();
    let w = 360 * scale;
    let h = 260 * scale;

    // Vertical subtle window gradient
    let mut canvas_v = Canvas::new(w, h, [240.0, 240.0, 240.0]);
    canvas_v.fill_gradient_v([246.0, 247.0, 250.0], [198.0, 204.0, 214.0]);
    let box_v = MeasurePixelRect::new(80 * scale, 60 * scale, 239 * scale, 159 * scale);
    canvas_v.draw_sharp_rect(box_v, [52.0, 120.0, 246.0]);
    let raster_v = canvas_v.to_raster();

    // Span along vertical gradient outside the box should run full height
    check_span(
        &mut stats,
        &raster_v,
        MeasurePixel::new(30 * scale, 120 * scale),
        MeasureAxis::Vertical,
        [None, None, Some(0), Some(h - 1)],
    );
    // Horizontal span from left edge to box
    check_span(
        &mut stats,
        &raster_v,
        MeasurePixel::new(40 * scale, 110 * scale),
        MeasureAxis::Horizontal,
        [Some(0), Some(box_v.min_x - 1), None, None],
    );
    // Box-snap on vertical gradient
    check_snap(
        &mut stats,
        &raster_v,
        MeasurePixelRect::new(
            box_v.min_x - 25 * scale,
            box_v.min_y - 25 * scale,
            box_v.max_x + 25 * scale,
            box_v.max_y + 25 * scale,
        ),
        box_v,
    );

    // Horizontal subtle gradient
    let mut canvas_h = Canvas::new(w, h, [230.0, 230.0, 230.0]);
    canvas_h.fill_gradient_h([220.0, 232.0, 248.0], [176.0, 198.0, 224.0]);
    let box_h = MeasurePixelRect::new(110 * scale, 70 * scale, 249 * scale, 189 * scale);
    canvas_h.draw_rounded_rect(
        f64::from(box_h.min_x),
        f64::from(box_h.min_y),
        f64::from(box_h.max_x + 1),
        f64::from(box_h.max_y + 1),
        6.0 * f64::from(scale),
        [255.0, 255.0, 255.0],
    );
    let raster_h = canvas_h.to_raster();

    check_span(
        &mut stats,
        &raster_h,
        MeasurePixel::new(180 * scale, 30 * scale),
        MeasureAxis::Horizontal,
        [Some(0), Some(w - 1), None, None],
    );
    check_snap(
        &mut stats,
        &raster_h,
        MeasurePixelRect::new(
            box_h.min_x - 20 * scale,
            box_h.min_y - 20 * scale,
            box_h.max_x + 20 * scale,
            box_h.max_y + 20 * scale,
        ),
        box_h,
    );

    stats
}

fn run_noisy_background_scene(scale: i32) -> ProbeStats {
    let mut stats = ProbeStats::default();
    let w = 420 * scale;
    let h = 280 * scale;
    let mut canvas = Canvas::new(w, h, [215.0, 222.0, 232.0]);

    let card1 = MeasurePixelRect::new(70 * scale, 50 * scale, 189 * scale, 199 * scale);
    let card2 = MeasurePixelRect::new(230 * scale, 60 * scale, 349 * scale, 189 * scale);
    canvas.draw_sharp_rect(card1, [252.0, 252.0, 255.0]);
    canvas.draw_sharp_rect(card2, [35.0, 42.0, 56.0]);

    // Frosted glass / wallpaper grain across entire scene
    canvas.add_noise(1337 + scale as u64, 5);
    let raster = canvas.to_raster();

    // Gap from left border to light card on noisy background
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(35 * scale, 125 * scale),
        MeasureAxis::Horizontal,
        [Some(0), Some(card1.min_x - 1), None, None],
    );
    // Gap between light card and dark card
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(210 * scale, 125 * scale),
        MeasureAxis::Horizontal,
        [Some(card1.max_x + 1), Some(card2.min_x - 1), None, None],
    );
    // Inside light card
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(130 * scale, 125 * scale),
        MeasureAxis::Both,
        [
            Some(card1.min_x),
            Some(card1.max_x),
            Some(card1.min_y),
            Some(card1.max_y),
        ],
    );
    // Inside dark card
    check_span(
        &mut stats,
        &raster,
        MeasurePixel::new(290 * scale, 125 * scale),
        MeasureAxis::Both,
        [
            Some(card2.min_x),
            Some(card2.max_x),
            Some(card2.min_y),
            Some(card2.max_y),
        ],
    );
    // Box-snap on noisy background
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            card1.min_x - 18 * scale,
            card1.min_y - 18 * scale,
            card1.max_x + 18 * scale,
            card1.max_y + 18 * scale,
        ),
        card1,
    );
    check_snap(
        &mut stats,
        &raster,
        MeasurePixelRect::new(
            card2.min_x - 18 * scale,
            card2.min_y - 18 * scale,
            card2.max_x + 18 * scale,
            card2.max_y + 18 * scale,
        ),
        card2,
    );

    stats
}

#[test]
fn synthetic_1x_and_2x_accuracy_benchmark() {
    let mut overall = ProbeStats::default();

    for scale in [1, 2] {
        let buttons = run_buttons_scene(scale);
        let shadows = run_shadow_cards_scene(scale);
        let aa_rects = run_aa_rounded_rects_scene(scale);
        let gradients = run_gradient_scene(scale);
        let noisy = run_noisy_background_scene(scale);

        for (name, s) in [
            ("buttons", &buttons),
            ("shadows", &shadows),
            ("aa_rounded_rects", &aa_rects),
            ("gradients", &gradients),
            ("noisy_bg", &noisy),
        ] {
            eprintln!(
                "[{}x] {name}: {}/{} ({:.1}%)",
                scale,
                s.hits,
                s.total,
                s.accuracy()
            );
            overall.merge(s);
        }
    }

    let overall_acc = overall.accuracy();
    eprintln!(
        "Overall accuracy: {}/{} ({:.2}%)",
        overall.hits, overall.total, overall_acc
    );
    assert!(
        overall_acc >= 95.0,
        "Expected >= 95.0% accuracy within 1 px across synthetic 1x/2x UI scenes, got {:.2}% ({}/{})",
        overall_acc,
        overall.hits,
        overall.total
    );
}
