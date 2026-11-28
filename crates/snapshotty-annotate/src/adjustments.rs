use image::{Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use snapshotty_core::Point;

use crate::background::gaussian_blur_rgba;

// =============================================================================
// Filter Presets (all 15)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ImageFilterPreset {
    #[default]
    None,
    Vivid,
    Warm,
    Cool,
    Dramatic,
    Matte,
    Mono,
    Noir,
    Tonal,
    Sepia,
    Chrome,
    Fade,
    Instant,
    Process,
    Transfer,
}

impl ImageFilterPreset {
    pub const ALL: [Self; 15] = [
        Self::None,
        Self::Vivid,
        Self::Warm,
        Self::Cool,
        Self::Dramatic,
        Self::Matte,
        Self::Mono,
        Self::Noir,
        Self::Tonal,
        Self::Sepia,
        Self::Chrome,
        Self::Fade,
        Self::Instant,
        Self::Process,
        Self::Transfer,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Vivid => "vivid",
            Self::Warm => "warm",
            Self::Cool => "cool",
            Self::Dramatic => "dramatic",
            Self::Matte => "matte",
            Self::Mono => "mono",
            Self::Noir => "noir",
            Self::Tonal => "tonal",
            Self::Sepia => "sepia",
            Self::Chrome => "chrome",
            Self::Fade => "fade",
            Self::Instant => "instant",
            Self::Process => "process",
            Self::Transfer => "transfer",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::None => "Original",
            Self::Vivid => "Vivid",
            Self::Warm => "Warm",
            Self::Cool => "Cool",
            Self::Dramatic => "Dramatic",
            Self::Matte => "Matte",
            Self::Mono => "Mono",
            Self::Noir => "Noir",
            Self::Tonal => "Tonal",
            Self::Sepia => "Sepia",
            Self::Chrome => "Chrome",
            Self::Fade => "Fade",
            Self::Instant => "Instant",
            Self::Process => "Process",
            Self::Transfer => "Transfer",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("original") {
            return Some(Self::None);
        }
        Self::ALL
            .into_iter()
            .find(|p| p.raw_value().eq_ignore_ascii_case(trimmed))
    }
}

impl Serialize for ImageFilterPreset {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.raw_value())
    }
}

impl<'de> Deserialize<'de> for ImageFilterPreset {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = Option::<String>::deserialize(deserializer)?;
        Ok(s.as_deref().and_then(Self::from_raw).unwrap_or(Self::None))
    }
}

// =============================================================================
// Slider Model (14 sliders + preset + intensity)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImageAdjustments {
    pub exposure: f64,
    pub brightness: f64,
    pub contrast: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
    pub temperature: f64,
    pub tint: f64,
    pub saturation: f64,
    pub vibrance: f64,
    pub clarity: f64,
    pub sharpness: f64,
    pub vignette: f64,
    pub preset: ImageFilterPreset,
    pub preset_intensity: f64,
}

impl Default for ImageAdjustments {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl ImageAdjustments {
    pub const IDENTITY: Self = Self {
        exposure: 0.0,
        brightness: 0.0,
        contrast: 0.0,
        highlights: 0.0,
        shadows: 0.0,
        whites: 0.0,
        blacks: 0.0,
        temperature: 0.0,
        tint: 0.0,
        saturation: 0.0,
        vibrance: 0.0,
        clarity: 0.0,
        sharpness: 0.0,
        vignette: 0.0,
        preset: ImageFilterPreset::None,
        preset_intensity: 100.0,
    };

    pub fn is_identity(&self) -> bool {
        !self.has_light_changes()
            && !self.has_color_changes()
            && !self.has_effect_changes()
            && !self.has_visible_preset()
    }

    pub fn has_light_changes(&self) -> bool {
        self.exposure != 0.0
            || self.brightness != 0.0
            || self.contrast != 0.0
            || self.has_tone_curve_changes()
    }

    pub fn has_tone_curve_changes(&self) -> bool {
        self.highlights != 0.0 || self.shadows != 0.0 || self.whites != 0.0 || self.blacks != 0.0
    }

    pub fn has_color_changes(&self) -> bool {
        self.temperature != 0.0
            || self.tint != 0.0
            || self.saturation != 0.0
            || self.vibrance != 0.0
    }

    pub fn has_effect_changes(&self) -> bool {
        self.clarity != 0.0 || self.sharpness != 0.0 || self.vignette != 0.0
    }

    pub fn has_visible_preset(&self) -> bool {
        self.preset != ImageFilterPreset::None && self.preset_intensity > 0.0
    }

    pub fn has_color_control_changes(&self) -> bool {
        self.brightness != 0.0 || self.contrast != 0.0 || self.saturation != 0.0
    }

    pub fn clamped(&self) -> Self {
        fn clamp(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        }
        Self {
            exposure: clamp(self.exposure, -100.0, 100.0, 0.0),
            brightness: clamp(self.brightness, -100.0, 100.0, 0.0),
            contrast: clamp(self.contrast, -100.0, 100.0, 0.0),
            highlights: clamp(self.highlights, -100.0, 100.0, 0.0),
            shadows: clamp(self.shadows, -100.0, 100.0, 0.0),
            whites: clamp(self.whites, -100.0, 100.0, 0.0),
            blacks: clamp(self.blacks, -100.0, 100.0, 0.0),
            temperature: clamp(self.temperature, -100.0, 100.0, 0.0),
            tint: clamp(self.tint, -100.0, 100.0, 0.0),
            saturation: clamp(self.saturation, -100.0, 100.0, 0.0),
            vibrance: clamp(self.vibrance, -100.0, 100.0, 0.0),
            clarity: clamp(self.clarity, -100.0, 100.0, 0.0),
            sharpness: clamp(self.sharpness, 0.0, 100.0, 0.0),
            vignette: clamp(self.vignette, -100.0, 100.0, 0.0),
            preset: self.preset,
            preset_intensity: clamp(self.preset_intensity, 0.0, 100.0, 100.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageAdjustmentGroup {
    Light,
    Color,
    Effects,
}

impl ImageAdjustmentGroup {
    pub fn reset(self, adj: &ImageAdjustments) -> ImageAdjustments {
        let mut out = *adj;
        match self {
            Self::Light => {
                out.exposure = 0.0;
                out.brightness = 0.0;
                out.contrast = 0.0;
                out.highlights = 0.0;
                out.shadows = 0.0;
                out.whites = 0.0;
                out.blacks = 0.0;
            }
            Self::Color => {
                out.temperature = 0.0;
                out.tint = 0.0;
                out.saturation = 0.0;
                out.vibrance = 0.0;
            }
            Self::Effects => {
                out.clarity = 0.0;
                out.sharpness = 0.0;
                out.vignette = 0.0;
            }
        }
        out
    }
}

// =============================================================================
// Renderer
// =============================================================================

pub struct AnnotateImageAdjustmentRenderer;

impl AnnotateImageAdjustmentRenderer {
    pub const DEFAULT_THUMBNAIL_SIZE: u32 = 168;

    /// Center-crops `source` to a square and downscales using Lanczos3 to `size × size`.
    pub fn make_thumbnail_base(source: &RgbaImage, size: u32) -> RgbaImage {
        let (w, h) = source.dimensions();
        if w == 0 || h == 0 || size == 0 {
            return source.clone();
        }
        let side = w.min(h);
        let x0 = (w - side) / 2;
        let y0 = (h - side) / 2;
        let cropped = image::imageops::crop_imm(source, x0, y0, side, side).to_image();
        let target = size.min(side).max(1);
        image::imageops::resize(
            &cropped,
            target,
            target,
            image::imageops::FilterType::Lanczos3,
        )
    }

    /// Applies non-destructive tone sliders, color balance, preset, clarity, sharpness,
    /// and vignette to `source`, preserving alpha and skipping neutral stages.
    pub fn apply(source: &RgbaImage, adj: &ImageAdjustments) -> RgbaImage {
        Self::apply_with_detail_scale(source, adj, 1.0)
    }

    pub fn apply_with_detail_scale(
        source: &RgbaImage,
        adj: &ImageAdjustments,
        detail_scale: f64,
    ) -> RgbaImage {
        let adj = adj.clamped();
        if adj.is_identity() || source.width() == 0 || source.height() == 0 {
            return source.clone();
        }

        let mut working = source.clone();

        // Stage 1: Fused per-pixel slider operations (Exposure, WB, ToneCurve, ColorControls, Vibrance)
        let has_per_pixel_sliders = adj.exposure != 0.0
            || adj.temperature != 0.0
            || adj.tint != 0.0
            || adj.has_tone_curve_changes()
            || adj.has_color_control_changes()
            || adj.vibrance != 0.0;

        if has_per_pixel_sliders {
            let tone_lut = if adj.has_tone_curve_changes() {
                Some(build_tone_lut(&adj))
            } else {
                None
            };
            apply_fused_sliders(&mut working, &adj, tone_lut.as_ref());
        }

        // Stage 2: Preset (with preset_intensity blend)
        if adj.has_visible_preset() {
            working = apply_preset(&working, adj.preset, adj.preset_intensity, detail_scale);
        }

        // Stage 3: Clarity (local contrast via wide-radius unsharp mask / blur dissolve)
        if adj.clarity != 0.0 {
            working = apply_clarity(&working, adj.clarity, detail_scale);
        }

        // Stage 4: Sharpness (0..100 -> 0..2 luminance sharpening)
        if adj.sharpness > 0.0 {
            working = apply_sharpness(&working, adj.sharpness, detail_scale);
        }

        // Stage 5: Vignette (-100..100)
        if adj.vignette != 0.0 {
            apply_vignette(&mut working, adj.vignette);
        }

        working
    }

    /// Monotonic 5-point tone curve control points matching the reference specification.
    pub fn tone_curve_points(adj: &ImageAdjustments) -> [Point; 5] {
        let endpoint_reach = 0.2;
        let mid_reach = 0.15;
        let blacks = adj.blacks / 100.0;
        let p0 = if blacks >= 0.0 {
            Point::new(0.0, blacks * endpoint_reach)
        } else {
            Point::new(-blacks * endpoint_reach, 0.0)
        };
        let whites = adj.whites / 100.0;
        let p4 = if whites >= 0.0 {
            Point::new(1.0 - whites * endpoint_reach, 1.0)
        } else {
            Point::new(1.0, 1.0 + whites * endpoint_reach)
        };
        let p1 = Point::new(0.25, 0.25 + (adj.shadows / 100.0) * mid_reach);
        let p3 = Point::new(0.75, 0.75 + (adj.highlights / 100.0) * mid_reach);
        let p2 = Point::new(
            0.5,
            0.5 + ((adj.shadows + adj.highlights) / 200.0) * mid_reach * 0.35,
        );
        let mut pts = [p0, p1, p2, p3, p4];
        for i in 1..pts.len() {
            pts[i].y = pts[i].y.max(pts[i - 1].y + 0.01);
        }
        pts
    }
}

fn build_tone_lut(adj: &ImageAdjustments) -> [f64; 256] {
    let pts = AnnotateImageAdjustmentRenderer::tone_curve_points(adj);
    let mut lut = [0.0; 256];
    for (i, out) in lut.iter_mut().enumerate() {
        let x = i as f64 / 255.0;
        *out = eval_monotonic_spline(&pts, x).clamp(0.0, 1.0);
    }
    lut
}

fn eval_monotonic_spline(pts: &[Point; 5], x: f64) -> f64 {
    if x <= pts[0].x {
        return pts[0].y;
    }
    if x >= pts[4].x {
        return pts[4].y;
    }
    let mut seg = 0usize;
    for i in 0..4 {
        if x >= pts[i].x && x <= pts[i + 1].x {
            seg = i;
            break;
        }
    }
    let dx = (pts[seg + 1].x - pts[seg].x).max(1e-6);
    let t = (x - pts[seg].x) / dx;
    let smooth = t * t * (3.0 - 2.0 * t);
    pts[seg].y * (1.0 - smooth) + pts[seg + 1].y * smooth
}

fn apply_fused_sliders(img: &mut RgbaImage, adj: &ImageAdjustments, tone_lut: Option<&[f64; 256]>) {
    let exp_mult = if adj.exposure != 0.0 {
        2.0f64.powf((adj.exposure / 100.0) * 2.0)
    } else {
        1.0
    };
    let has_wb = adj.temperature != 0.0 || adj.tint != 0.0;
    let (wb_r, wb_g, wb_b) = if has_wb {
        white_balance_gains(adj.temperature, adj.tint)
    } else {
        (1.0, 1.0, 1.0)
    };
    let has_cc = adj.has_color_control_changes();
    let cc_bright = (adj.brightness / 100.0) * 0.4;
    let cc_contrast = 1.0 + (adj.contrast / 100.0) * 0.5;
    let cc_sat = 1.0 + adj.saturation / 100.0;
    let vib = adj.vibrance / 100.0;

    img.as_mut().par_chunks_exact_mut(4).for_each(|px| {
        let mut r = f64::from(px[0]) / 255.0;
        let mut g = f64::from(px[1]) / 255.0;
        let mut b = f64::from(px[2]) / 255.0;

        if adj.exposure != 0.0 {
            r = (r * exp_mult).clamp(0.0, 1.0);
            g = (g * exp_mult).clamp(0.0, 1.0);
            b = (b * exp_mult).clamp(0.0, 1.0);
        }

        if has_wb {
            r = (r * wb_r).clamp(0.0, 1.0);
            g = (g * wb_g).clamp(0.0, 1.0);
            b = (b * wb_b).clamp(0.0, 1.0);
        }

        if let Some(lut) = tone_lut {
            r = lut[(r * 255.0).round() as usize];
            g = lut[(g * 255.0).round() as usize];
            b = lut[(b * 255.0).round() as usize];
        }

        if has_cc {
            r = ((r - 0.5) * cc_contrast + 0.5 + cc_bright).clamp(0.0, 1.0);
            g = ((g - 0.5) * cc_contrast + 0.5 + cc_bright).clamp(0.0, 1.0);
            b = ((b - 0.5) * cc_contrast + 0.5 + cc_bright).clamp(0.0, 1.0);
            if adj.saturation != 0.0 {
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                r = (luma + (r - luma) * cc_sat).clamp(0.0, 1.0);
                g = (luma + (g - luma) * cc_sat).clamp(0.0, 1.0);
                b = (luma + (b - luma) * cc_sat).clamp(0.0, 1.0);
            }
        }

        if vib != 0.0 {
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let sat = if max_c > 0.0 {
                (max_c - min_c) / max_c
            } else {
                0.0
            };
            let amt = vib * (1.0 - sat);
            let avg = (r + g + b) / 3.0;
            r = (r + (r - avg) * amt).clamp(0.0, 1.0);
            g = (g + (g - avg) * amt).clamp(0.0, 1.0);
            b = (b + (b - avg) * amt).clamp(0.0, 1.0);
        }

        px[0] = (r * 255.0).round() as u8;
        px[1] = (g * 255.0).round() as u8;
        px[2] = (b * 255.0).round() as u8;
    });
}

fn white_balance_gains(temperature: f64, tint: f64) -> (f64, f64, f64) {
    let t = temperature / 100.0;
    let kelvin = if t >= 0.0 {
        6500.0 + t * 6500.0
    } else {
        6500.0 + t * 3000.0
    };
    let (wr, wg, wb) = kelvin_to_rgb(kelvin);
    let (dr, dg, db) = kelvin_to_rgb(6500.0);
    // Higher assumed neutral kelvin makes D65 look warmer (boost R, lower B)
    let r_gain = (wr / dr).clamp(0.65, 1.45);
    let b_gain = (wb / db).clamp(0.65, 1.45);
    let g_base = (wg / dg).clamp(0.85, 1.15);
    let tint_shift = (tint / 100.0) * 0.22;
    let g_gain = (g_base * (1.0 - tint_shift)).clamp(0.65, 1.35);
    (r_gain, g_gain, b_gain)
}

fn kelvin_to_rgb(kelvin: f64) -> (f64, f64, f64) {
    let temp = (kelvin / 100.0).clamp(10.0, 400.0);
    let r = if temp <= 66.0 {
        255.0
    } else {
        (329.698727446 * (temp - 60.0).powf(-0.1332047592)).clamp(0.0, 255.0)
    };
    let g = if temp <= 66.0 {
        (99.4708025861 * temp.ln() - 161.1195681661).clamp(0.0, 255.0)
    } else {
        (288.1221695283 * (temp - 60.0).powf(-0.0755148492)).clamp(0.0, 255.0)
    };
    let b = if temp >= 66.0 {
        255.0
    } else if temp <= 19.0 {
        0.0
    } else {
        (138.5177312231 * (temp - 10.0).ln() - 305.0447927307).clamp(0.0, 255.0)
    };
    (r / 255.0, g / 255.0, b / 255.0)
}

fn apply_preset(
    source: &RgbaImage,
    preset: ImageFilterPreset,
    intensity_pct: f64,
    detail_scale: f64,
) -> RgbaImage {
    let mut filtered = match preset {
        ImageFilterPreset::None => return source.clone(),
        ImageFilterPreset::Vivid => {
            let p = ImageAdjustments {
                vibrance: 70.0,
                saturation: 10.0,
                contrast: 10.0,
                ..ImageAdjustments::IDENTITY
            };
            let mut out = source.clone();
            apply_fused_sliders(&mut out, &p, None);
            out
        }
        ImageFilterPreset::Warm => {
            let p = ImageAdjustments {
                temperature: 35.0,
                tint: 4.0,
                vibrance: 15.0,
                ..ImageAdjustments::IDENTITY
            };
            let mut out = source.clone();
            apply_fused_sliders(&mut out, &p, None);
            out
        }
        ImageFilterPreset::Cool => {
            let p = ImageAdjustments {
                temperature: -35.0,
                tint: -3.0,
                vibrance: 5.0,
                ..ImageAdjustments::IDENTITY
            };
            let mut out = source.clone();
            apply_fused_sliders(&mut out, &p, None);
            out
        }
        ImageFilterPreset::Dramatic => {
            let p = ImageAdjustments {
                contrast: 30.0,
                highlights: -25.0,
                shadows: -10.0,
                saturation: -15.0,
                ..ImageAdjustments::IDENTITY
            };
            let mut out = source.clone();
            let lut = build_tone_lut(&p);
            apply_fused_sliders(&mut out, &p, Some(&lut));
            out = apply_clarity(&out, 45.0, detail_scale);
            apply_vignette(&mut out, -35.0);
            out
        }
        ImageFilterPreset::Matte => {
            let p = ImageAdjustments {
                contrast: -12.0,
                highlights: -15.0,
                whites: -18.0,
                blacks: 40.0,
                saturation: -12.0,
                ..ImageAdjustments::IDENTITY
            };
            let mut out = source.clone();
            let lut = build_tone_lut(&p);
            apply_fused_sliders(&mut out, &p, Some(&lut));
            out
        }
        ImageFilterPreset::Mono => map_rgb_preset(source, |r, g, b| {
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (l, l, l)
        }),
        ImageFilterPreset::Noir => map_rgb_preset(source, |r, g, b| {
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let c = ((l - 0.5) * 1.45 + 0.48).clamp(0.0, 1.0);
            let s = c * c * (3.0 - 2.0 * c);
            (s, s, s)
        }),
        ImageFilterPreset::Tonal => map_rgb_preset(source, |r, g, b| {
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let t = (l * 0.92 + 0.04).clamp(0.0, 1.0);
            (t, t, t)
        }),
        ImageFilterPreset::Sepia => map_rgb_preset(source, |r, g, b| {
            let sr = (0.393 * r + 0.769 * g + 0.189 * b).clamp(0.0, 1.0);
            let sg = (0.349 * r + 0.686 * g + 0.168 * b).clamp(0.0, 1.0);
            let sb = (0.272 * r + 0.534 * g + 0.131 * b).clamp(0.0, 1.0);
            (
                r * 0.15 + sr * 0.85,
                g * 0.15 + sg * 0.85,
                b * 0.15 + sb * 0.85,
            )
        }),
        ImageFilterPreset::Chrome => map_rgb_preset(source, |r, g, b| {
            let nr = ((r - 0.5) * 1.18 + 0.5).clamp(0.0, 1.0);
            let ng = ((g - 0.5) * 1.15 + 0.5).clamp(0.0, 1.0);
            let nb = ((b - 0.5) * 1.12 + 0.52).clamp(0.0, 1.0);
            let l = 0.2126 * nr + 0.7152 * ng + 0.0722 * nb;
            (
                (l + (nr - l) * 1.25).clamp(0.0, 1.0),
                (l + (ng - l) * 1.25).clamp(0.0, 1.0),
                (l + (nb - l) * 1.25).clamp(0.0, 1.0),
            )
        }),
        ImageFilterPreset::Fade => map_rgb_preset(source, |r, g, b| {
            let lift = |v: f64| (v * 0.82 + 0.12).clamp(0.0, 1.0);
            let fr = lift(r);
            let fg = lift(g);
            let fb = lift(b) * 0.98 + 0.02;
            let l = 0.2126 * fr + 0.7152 * fg + 0.0722 * fb;
            (
                (l + (fr - l) * 0.78).clamp(0.0, 1.0),
                (l + (fg - l) * 0.78).clamp(0.0, 1.0),
                (l + (fb - l) * 0.78).clamp(0.0, 1.0),
            )
        }),
        ImageFilterPreset::Instant => map_rgb_preset(source, |r, g, b| {
            (
                (r * 1.05 + 0.04).clamp(0.0, 1.0),
                (g * 1.01 + 0.02).clamp(0.0, 1.0),
                (b * 0.84 + 0.06).clamp(0.0, 1.0),
            )
        }),
        ImageFilterPreset::Process => map_rgb_preset(source, |r, g, b| {
            (
                (r * 0.90 + 0.02).clamp(0.0, 1.0),
                ((g - 0.5) * 1.18 + 0.53).clamp(0.0, 1.0),
                ((b - 0.5) * 1.10 + 0.54).clamp(0.0, 1.0),
            )
        }),
        ImageFilterPreset::Transfer => map_rgb_preset(source, |r, g, b| {
            (
                ((r - 0.5) * 1.06 + 0.55).clamp(0.0, 1.0),
                ((g - 0.5) * 1.04 + 0.52).clamp(0.0, 1.0),
                ((b - 0.5) * 0.92 + 0.45).clamp(0.0, 1.0),
            )
        }),
    };

    let t = (intensity_pct / 100.0).clamp(0.0, 1.0);
    if t < 1.0 {
        for (dst, src) in filtered.pixels_mut().zip(source.pixels()) {
            dst[0] = (f64::from(src[0]) * (1.0 - t) + f64::from(dst[0]) * t).round() as u8;
            dst[1] = (f64::from(src[1]) * (1.0 - t) + f64::from(dst[1]) * t).round() as u8;
            dst[2] = (f64::from(src[2]) * (1.0 - t) + f64::from(dst[2]) * t).round() as u8;
            dst[3] = src[3];
        }
    }
    filtered
}

fn map_rgb_preset<F>(source: &RgbaImage, f: F) -> RgbaImage
where
    F: Fn(f64, f64, f64) -> (f64, f64, f64) + Sync,
{
    let mut out = source.clone();
    out.as_mut().par_chunks_exact_mut(4).for_each(|px| {
        let r = f64::from(px[0]) / 255.0;
        let g = f64::from(px[1]) / 255.0;
        let b = f64::from(px[2]) / 255.0;
        let (nr, ng, nb) = f(r, g, b);
        px[0] = (nr.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[1] = (ng.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[2] = (nb.clamp(0.0, 1.0) * 255.0).round() as u8;
    });
    out
}

fn apply_clarity(source: &RgbaImage, clarity: f64, detail_scale: f64) -> RgbaImage {
    let radius = (18.0 * detail_scale).max(1.0);
    let blurred = gaussian_blur_rgba(source, radius);
    let mut out = source.clone();
    if clarity > 0.0 {
        let amount = (clarity / 100.0) * 0.7;
        for (dst, (src_px, blur_px)) in out.pixels_mut().zip(source.pixels().zip(blurred.pixels()))
        {
            for c in 0..3 {
                let s = f64::from(src_px[c]);
                let b = f64::from(blur_px[c]);
                dst[c] = (s + (s - b) * amount).clamp(0.0, 255.0).round() as u8;
            }
            dst[3] = src_px[3];
        }
    } else {
        let t = (-clarity / 100.0) * 0.5;
        for (dst, (src_px, blur_px)) in out.pixels_mut().zip(source.pixels().zip(blurred.pixels()))
        {
            for c in 0..3 {
                let s = f64::from(src_px[c]);
                let b = f64::from(blur_px[c]);
                dst[c] = (s * (1.0 - t) + b * t).clamp(0.0, 255.0).round() as u8;
            }
            dst[3] = src_px[3];
        }
    }
    out
}

fn apply_sharpness(source: &RgbaImage, sharpness: f64, detail_scale: f64) -> RgbaImage {
    let amount = (sharpness / 100.0) * 2.0;
    let radius = (1.69 * detail_scale).max(0.5);
    let blurred = gaussian_blur_rgba(source, radius);
    let mut out = source.clone();
    for (dst, (src_px, blur_px)) in out.pixels_mut().zip(source.pixels().zip(blurred.pixels())) {
        let ls = 0.2126 * f64::from(src_px[0])
            + 0.7152 * f64::from(src_px[1])
            + 0.0722 * f64::from(src_px[2]);
        let lb = 0.2126 * f64::from(blur_px[0])
            + 0.7152 * f64::from(blur_px[1])
            + 0.0722 * f64::from(blur_px[2]);
        let dl = (ls - lb) * amount;
        for c in 0..3 {
            dst[c] = (f64::from(src_px[c]) + dl).clamp(0.0, 255.0).round() as u8;
        }
        dst[3] = src_px[3];
    }
    out
}

fn apply_vignette(img: &mut RgbaImage, vignette: f64) {
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 {
        return;
    }
    let cx = f64::from(w) * 0.5;
    let cy = f64::from(h) * 0.5;
    let half_diag = (cx * cx + cy * cy).sqrt();
    let radius = (half_diag * 0.85).max(1.0);
    // Negative vignette darkens corners; positive vignette lightens corners.
    let strength = vignette / 100.0;
    let falloff = 0.6;
    for y in 0..h {
        let dy = f64::from(y) + 0.5 - cy;
        for x in 0..w {
            let dx = f64::from(x) + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let norm = (dist / radius).clamp(0.0, 1.5);
            let weight = (norm * norm * falloff).clamp(0.0, 1.0);
            let factor = 1.0 + strength * weight;
            let px = img.get_pixel_mut(x, y);
            let r = (f64::from(px[0]) * factor).clamp(0.0, 255.0).round() as u8;
            let g = (f64::from(px[1]) * factor).clamp(0.0, 255.0).round() as u8;
            let b = (f64::from(px[2]) * factor).clamp(0.0, 255.0).round() as u8;
            *px = Rgba([r, g, b, px[3]]);
        }
    }
}
