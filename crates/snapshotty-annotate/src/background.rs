use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use image::{Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use snapshotty_core::{Color, Point, Rect, Size, SnapshottyPaths};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

// =============================================================================
// Cairo <-> RgbaImage Conversion Helpers
// =============================================================================

/// Converts an unpremultiplied `image::RgbaImage` to a Cairo `Format::ARgb32` surface
/// (native-endian premultiplied ARGB).
pub fn rgba_to_cairo_surface(img: &RgbaImage) -> Result<cairo::ImageSurface> {
    let w = i32::try_from(img.width()).context("image width exceeds i32::MAX")?;
    let h = i32::try_from(img.height()).context("image height exceeds i32::MAX")?;
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h)
        .map_err(|e| anyhow::anyhow!("cairo ImageSurface create failed: {e}"))?;
    let stride = surface.stride() as usize;
    {
        let mut data = surface
            .data()
            .map_err(|e| anyhow::anyhow!("cairo surface data lock failed: {e}"))?;
        let raw = img.as_raw();
        let uw = img.width() as usize;
        let uh = img.height() as usize;
        for y in 0..uh {
            let src_row = &raw[y * uw * 4..(y + 1) * uw * 4];
            let dst_row = &mut data[y * stride..y * stride + uw * 4];
            for x in 0..uw {
                let r = src_row[x * 4] as u32;
                let g = src_row[x * 4 + 1] as u32;
                let b = src_row[x * 4 + 2] as u32;
                let a = src_row[x * 4 + 3] as u32;
                let (rp, gp, bp) = if a == 255 {
                    (r, g, b)
                } else if a == 0 {
                    (0, 0, 0)
                } else {
                    (
                        (r * a + 127) / 255,
                        (g * a + 127) / 255,
                        (b * a + 127) / 255,
                    )
                };
                let word = (a << 24) | (rp << 16) | (gp << 8) | bp;
                let bytes = word.to_ne_bytes();
                dst_row[x * 4..x * 4 + 4].copy_from_slice(&bytes);
            }
        }
    }
    surface.mark_dirty();
    Ok(surface)
}

/// Converts a Cairo `Format::ARgb32` surface (native-endian premultiplied ARGB)
/// back to an unpremultiplied `image::RgbaImage`.
pub fn cairo_surface_to_rgba(surface: &mut cairo::ImageSurface) -> Result<RgbaImage> {
    surface.flush();
    let w = surface.width().max(0) as usize;
    let h = surface.height().max(0) as usize;
    let stride = surface.stride() as usize;
    let data = surface
        .data()
        .map_err(|e| anyhow::anyhow!("cairo surface data read failed: {e}"))?;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let src_row = &data[y * stride..y * stride + w * 4];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let word = u32::from_ne_bytes([
                src_row[x * 4],
                src_row[x * 4 + 1],
                src_row[x * 4 + 2],
                src_row[x * 4 + 3],
            ]);
            let a = ((word >> 24) & 0xFF) as u8;
            let rp = ((word >> 16) & 0xFF) as u8;
            let gp = ((word >> 8) & 0xFF) as u8;
            let bp = (word & 0xFF) as u8;
            let (r, g, b) = if a == 0 {
                (0, 0, 0)
            } else if a == 255 {
                (rp, gp, bp)
            } else {
                let a16 = u16::from(a);
                (
                    ((u16::from(rp) * 255 + a16 / 2) / a16).min(255) as u8,
                    ((u16::from(gp) * 255 + a16 / 2) / a16).min(255) as u8,
                    ((u16::from(bp) * 255 + a16 / 2) / a16).min(255) as u8,
                )
            };
            dst_row[x * 4] = r;
            dst_row[x * 4 + 1] = g;
            dst_row[x * 4 + 2] = b;
            dst_row[x * 4 + 3] = a;
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, out)
        .context("failed to build RgbaImage from Cairo buffer")
}

pub fn cairo_rounded_rect_path(cr: &cairo::Context, rect: Rect, radius: f64) {
    let rect = rect.standardized();
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let r = radius.clamp(0.0, rect.width.min(rect.height) * 0.5);
    if r <= 0.0 {
        cr.rectangle(rect.x, rect.y, rect.width, rect.height);
        return;
    }
    let x0 = rect.min_x();
    let y0 = rect.min_y();
    let x1 = rect.max_x();
    let y1 = rect.max_y();
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x1 - r, y0 + r, r, -pi * 0.5, 0.0);
    cr.arc(x1 - r, y1 - r, r, 0.0, pi * 0.5);
    cr.arc(x0 + r, y1 - r, r, pi * 0.5, pi);
    cr.arc(x0 + r, y0 + r, r, pi, pi * 1.5);
    cr.close_path();
}

// =============================================================================
// Background Styles, Gradients, Wallpapers, Aspect Ratios
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum BackgroundStyle {
    #[default]
    None,
    Gradient(GradientPreset),
    Wallpaper(PathBuf),
    Blurred(PathBuf),
    SolidColor(Color),
}

impl BackgroundStyle {
    pub fn supports_blurred_background_effect(&self) -> bool {
        matches!(
            self,
            Self::Wallpaper(_) | Self::Blurred(_) | Self::SolidColor(_)
        )
    }

    pub fn blurred_effect_image_path(&self) -> Option<&PathBuf> {
        match self {
            Self::Wallpaper(p) | Self::Blurred(p) => Some(p),
            Self::None | Self::Gradient(_) | Self::SolidColor(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum BlurredBackgroundEffect {
    #[default]
    Soft,
    Frosted,
    Vivid,
    Dim,
}

impl BlurredBackgroundEffect {
    pub const ALL: [Self; 4] = [Self::Soft, Self::Frosted, Self::Vivid, Self::Dim];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Frosted => "frosted",
            Self::Vivid => "vivid",
            Self::Dim => "dim",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.raw_value() == raw.trim())
    }

    pub fn blur_radius(self) -> f64 {
        match self {
            Self::Soft => 18.0,
            Self::Frosted => 30.0,
            Self::Vivid => 22.0,
            Self::Dim => 24.0,
        }
    }

    pub fn saturation(self) -> f64 {
        match self {
            Self::Soft => 1.0,
            Self::Frosted => 0.85,
            Self::Vivid => 1.35,
            Self::Dim => 0.9,
        }
    }

    pub fn brightness(self) -> f64 {
        match self {
            Self::Soft => 0.0,
            Self::Frosted => 0.06,
            Self::Vivid => 0.02,
            Self::Dim => -0.06,
        }
    }

    pub fn tint_color(self) -> Color {
        match self {
            Self::Soft | Self::Frosted => Color::WHITE,
            Self::Vivid => Color::from_hex_u32(0xFF9500),
            Self::Dim => Color::BLACK,
        }
    }

    pub fn tint_opacity(self) -> f64 {
        match self {
            Self::Soft => 0.08,
            Self::Frosted => 0.28,
            Self::Vivid => 0.10,
            Self::Dim => 0.24,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum GradientPreset {
    PinkOrange,
    #[default]
    BluePurple,
    GreenBlue,
    OrangeRed,
    PurplePink,
    BlueGreen,
    YellowOrange,
    CyanBlue,
}

impl GradientPreset {
    pub const ALL: [Self; 8] = [
        Self::PinkOrange,
        Self::BluePurple,
        Self::GreenBlue,
        Self::OrangeRed,
        Self::PurplePink,
        Self::BlueGreen,
        Self::YellowOrange,
        Self::CyanBlue,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::PinkOrange => "pinkOrange",
            Self::BluePurple => "bluePurple",
            Self::GreenBlue => "greenBlue",
            Self::OrangeRed => "orangeRed",
            Self::PurplePink => "purplePink",
            Self::BlueGreen => "blueGreen",
            Self::YellowOrange => "yellowOrange",
            Self::CyanBlue => "cyanBlue",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.raw_value() == raw.trim())
    }

    pub fn colors(self) -> [Color; 2] {
        let pink = Color::from_hex_u32(0xFF2D55);
        let orange = Color::from_hex_u32(0xFF9500);
        let blue = Color::from_hex_u32(0x007AFF);
        let purple = Color::from_hex_u32(0xAF52DE);
        let green = Color::from_hex_u32(0x34C759);
        let red = Color::from_hex_u32(0xFF3B30);
        let yellow = Color::from_hex_u32(0xFFCC00);
        let cyan = Color::from_hex_u32(0x32ADE6);
        match self {
            Self::PinkOrange => [pink, orange],
            Self::BluePurple => [blue, purple],
            Self::GreenBlue => [green, blue],
            Self::OrangeRed => [orange, red],
            Self::PurplePink => [purple, pink],
            Self::BlueGreen => [blue, green],
            Self::YellowOrange => [yellow, orange],
            Self::CyanBlue => [cyan, blue],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundledWallpaper {
    pub id: &'static str,
    pub file_name: &'static str,
    pub display_name: &'static str,
}

pub const BUNDLED_WALLPAPERS: [BundledWallpaper; 12] = [
    BundledWallpaper {
        id: "wallpaper-01",
        file_name: "wallpaper-01.jpg",
        display_name: "Abstract Blue",
    },
    BundledWallpaper {
        id: "wallpaper-02",
        file_name: "wallpaper-02.jpg",
        display_name: "Abstract Amber",
    },
    BundledWallpaper {
        id: "wallpaper-03",
        file_name: "wallpaper-03.jpg",
        display_name: "Abstract Cyan",
    },
    BundledWallpaper {
        id: "wallpaper-04",
        file_name: "wallpaper-04.jpg",
        display_name: "Abstract Magenta",
    },
    BundledWallpaper {
        id: "wallpaper-05",
        file_name: "wallpaper-05.jpg",
        display_name: "Abstract Violet",
    },
    BundledWallpaper {
        id: "wallpaper-06",
        file_name: "wallpaper-06.jpg",
        display_name: "Helios Dark",
    },
    BundledWallpaper {
        id: "wallpaper-07",
        file_name: "wallpaper-07.jpg",
        display_name: "Horizon Blue",
    },
    BundledWallpaper {
        id: "wallpaper-08",
        file_name: "wallpaper-08.jpg",
        display_name: "Studio Dark",
    },
    BundledWallpaper {
        id: "wallpaper-09",
        file_name: "wallpaper-09.jpg",
        display_name: "Monolith Dark",
    },
    BundledWallpaper {
        id: "wallpaper-10",
        file_name: "wallpaper-10.jpg",
        display_name: "Monolith Light",
    },
    BundledWallpaper {
        id: "wallpaper-11",
        file_name: "wallpaper-11.jpg",
        display_name: "Alpine Dark",
    },
    BundledWallpaper {
        id: "wallpaper-12",
        file_name: "wallpaper-12.jpg",
        display_name: "Alpine Light",
    },
];

/// Resolves bundled wallpaper files inside `dir`, returning `(metadata, path)` pairs
/// for every wallpaper file present on disk.
pub fn bundled_wallpapers_in(dir: &Path) -> Vec<(BundledWallpaper, PathBuf)> {
    BUNDLED_WALLPAPERS
        .into_iter()
        .filter_map(|wp| {
            let p = dir.join(wp.file_name);
            p.is_file().then_some((wp, p))
        })
        .collect()
}

/// Discovers bundled wallpapers from Snapshotty's installed/workspace wallpaper directories.
pub fn discover_bundled_wallpapers() -> Vec<(BundledWallpaper, PathBuf)> {
    let candidates = [
        SnapshottyPaths::resolve().wallpapers_dir(),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("wallpapers"),
    ];
    for dir in candidates {
        let found = bundled_wallpapers_in(&dir);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ImageAlignment {
    TopLeft,
    Top,
    TopRight,
    Left,
    #[default]
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl ImageAlignment {
    pub const ALL: [Self; 9] = [
        Self::TopLeft,
        Self::Top,
        Self::TopRight,
        Self::Left,
        Self::Center,
        Self::Right,
        Self::BottomLeft,
        Self::Bottom,
        Self::BottomRight,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::TopLeft => "topLeft",
            Self::Top => "top",
            Self::TopRight => "topRight",
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
            Self::BottomLeft => "bottomLeft",
            Self::Bottom => "bottom",
            Self::BottomRight => "bottomRight",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.raw_value() == raw.trim())
    }

    /// Destination origin in top-left canvas coordinates (`y` down).
    pub fn destination_origin(self, image_size: Size, total_size: Size) -> Point {
        let extra_w = (total_size.width - image_size.width).max(0.0);
        let extra_h = (total_size.height - image_size.height).max(0.0);
        match self {
            Self::TopLeft => Point::new(0.0, 0.0),
            Self::Top => Point::new(extra_w * 0.5, 0.0),
            Self::TopRight => Point::new(extra_w, 0.0),
            Self::Left => Point::new(0.0, extra_h * 0.5),
            Self::Center => Point::new(extra_w * 0.5, extra_h * 0.5),
            Self::Right => Point::new(extra_w, extra_h * 0.5),
            Self::BottomLeft => Point::new(0.0, extra_h),
            Self::Bottom => Point::new(extra_w * 0.5, extra_h),
            Self::BottomRight => Point::new(extra_w, extra_h),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AspectRatioOrientation {
    #[default]
    Horizontal,
    Vertical,
}

impl AspectRatioOrientation {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "horizontal" => Some(Self::Horizontal),
            "vertical" => Some(Self::Vertical),
            _ => None,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AspectRatioOption {
    #[default]
    #[serde(rename = "Auto")]
    Auto,
    #[serde(rename = "Free")]
    Free,
    #[serde(rename = "1:1")]
    Square,
    #[serde(rename = "4:3")]
    Ratio4x3,
    #[serde(rename = "3:2")]
    Ratio3x2,
    #[serde(rename = "16:9")]
    Ratio16x9,
}

impl AspectRatioOption {
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::Free,
        Self::Square,
        Self::Ratio4x3,
        Self::Ratio3x2,
        Self::Ratio16x9,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Free => "Free",
            Self::Square => "1:1",
            Self::Ratio4x3 => "4:3",
            Self::Ratio3x2 => "3:2",
            Self::Ratio16x9 => "16:9",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.raw_value() == raw.trim())
    }

    pub fn supports_orientation(self) -> bool {
        matches!(self, Self::Ratio4x3 | Self::Ratio3x2 | Self::Ratio16x9)
    }

    pub fn target_ratio(
        self,
        foreground_size: Size,
        orientation: AspectRatioOrientation,
    ) -> Option<f64> {
        let base_ratio = match self {
            Self::Auto => {
                if foreground_size.width > 0.0 && foreground_size.height > 0.0 {
                    Some(foreground_size.width / foreground_size.height)
                } else {
                    None
                }
            }
            Self::Free => None,
            Self::Square => Some(1.0),
            Self::Ratio4x3 => Some(4.0 / 3.0),
            Self::Ratio3x2 => Some(3.0 / 2.0),
            Self::Ratio16x9 => Some(16.0 / 9.0),
        }?;
        if self.supports_orientation() && orientation == AspectRatioOrientation::Vertical {
            Some(1.0 / base_ratio)
        } else {
            Some(base_ratio)
        }
    }

    pub fn canvas_size(
        self,
        foreground_size: Size,
        padding: f64,
        alignment_space: f64,
        orientation: AspectRatioOrientation,
    ) -> Size {
        let nw = foreground_size.width.max(1.0);
        let nh = foreground_size.height.max(1.0);
        let min_w = nw + padding.max(0.0) * 2.0 + alignment_space.max(0.0);
        let min_h = nh + padding.max(0.0) * 2.0 + alignment_space.max(0.0);
        let Some(target) = self.target_ratio(Size::new(nw, nh), orientation) else {
            return Size::new(min_w, min_h);
        };
        if target <= 0.0 {
            return Size::new(min_w, min_h);
        }
        let min_ratio = min_w / min_h;
        if min_ratio < target {
            Size::new(min_h * target, min_h)
        } else {
            Size::new(min_w, min_w / target)
        }
    }
}

// =============================================================================
// Canvas Effects & Preset Store
// =============================================================================

pub const CANVAS_DEFAULT_CORNER_RADIUS: f64 = 0.0;
pub const CANVAS_DEFAULT_SHADOW_RADIUS: f64 = 15.0;
pub const CANVAS_DEFAULT_SHADOW_OFFSET_X: f64 = 0.0;
pub const CANVAS_DEFAULT_SHADOW_OFFSET_Y: f64 = 8.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasEffects {
    pub background: BackgroundStyle,
    pub is_blurred_background_enabled: bool,
    pub blur_effect: BlurredBackgroundEffect,
    pub padding: f64,
    pub inset: f64,
    pub auto_balance: bool,
    pub shadow: f64,
    pub corner_radius: f64,
    pub aspect_ratio: AspectRatioOption,
    pub orientation: AspectRatioOrientation,
    pub alignment: ImageAlignment,
}

impl Default for CanvasEffects {
    fn default() -> Self {
        Self {
            background: BackgroundStyle::None,
            is_blurred_background_enabled: false,
            blur_effect: BlurredBackgroundEffect::Soft,
            padding: 0.0,
            inset: 0.0,
            auto_balance: true,
            shadow: 0.3,
            corner_radius: CANVAS_DEFAULT_CORNER_RADIUS,
            aspect_ratio: AspectRatioOption::Auto,
            orientation: AspectRatioOrientation::Horizontal,
            alignment: ImageAlignment::Center,
        }
    }
}

impl CanvasEffects {
    pub fn is_blurred_background_active(&self) -> bool {
        if !self.background.supports_blurred_background_effect() {
            return false;
        }
        if matches!(self.background, BackgroundStyle::Blurred(_)) {
            return true;
        }
        self.is_blurred_background_enabled
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasPresetPayload {
    pub background: BackgroundStyle,
    #[serde(default)]
    pub is_blurred_background_enabled: bool,
    #[serde(default)]
    pub blur_effect: BlurredBackgroundEffect,
    pub padding: f64,
    pub shadow: f64,
    pub corner_radius: f64,
    #[serde(default)]
    pub aspect_ratio: AspectRatioOption,
    #[serde(default)]
    pub orientation: AspectRatioOrientation,
}

impl CanvasPresetPayload {
    pub fn from_effects(effects: &CanvasEffects) -> Self {
        Self {
            background: effects.background.clone(),
            is_blurred_background_enabled: effects.is_blurred_background_enabled,
            blur_effect: effects.blur_effect,
            padding: effects.padding,
            shadow: effects.shadow,
            corner_radius: effects.corner_radius,
            aspect_ratio: effects.aspect_ratio,
            orientation: effects.orientation,
        }
    }

    pub fn to_canvas_effects(&self) -> CanvasEffects {
        CanvasEffects {
            background: self.background.clone(),
            is_blurred_background_enabled: self.is_blurred_background_enabled
                && self.background.supports_blurred_background_effect(),
            blur_effect: self.blur_effect,
            padding: self.padding,
            inset: 0.0,
            auto_balance: true,
            shadow: self.shadow,
            corner_radius: self.corner_radius,
            aspect_ratio: self.aspect_ratio,
            orientation: self.orientation,
            alignment: ImageAlignment::Center,
        }
    }

    pub fn approximately_equals(&self, other: &Self, tol: f64) -> bool {
        let blur_match = self.is_blurred_background_enabled == other.is_blurred_background_enabled;
        let effect_match = if self.is_blurred_background_enabled {
            self.blur_effect == other.blur_effect
        } else {
            true
        };
        self.background == other.background
            && blur_match
            && effect_match
            && (self.padding - other.padding).abs() <= tol
            && (self.shadow - other.shadow).abs() <= tol
            && (self.corner_radius - other.corner_radius).abs() <= tol
            && self.aspect_ratio == other.aspect_ratio
            && self.orientation == other.orientation
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasPreset {
    pub id: Uuid,
    pub name: String,
    pub payload: CanvasPresetPayload,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CanvasPreset {
    pub fn new(name: impl Into<String>, payload: CanvasPresetPayload) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            payload,
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CanvasPresetStoreFile {
    presets: Vec<CanvasPreset>,
    default_preset_id: Option<Uuid>,
}

/// Persistent store for Annotate canvas presets and default preset selection.
#[derive(Debug, Clone)]
pub struct CanvasPresetStore {
    path: PathBuf,
}

impl CanvasPresetStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn for_paths(paths: &SnapshottyPaths) -> Self {
        Self {
            path: paths.data_dir.join("annotate-canvas-presets.json"),
        }
    }

    pub fn load_presets(&self) -> Vec<CanvasPreset> {
        let mut presets = self.read_file().presets;
        presets.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        presets
    }

    pub fn save_presets(&self, presets: &[CanvasPreset]) -> Result<()> {
        let mut file = self.read_file();
        let valid_ids: HashSet<Uuid> = presets.iter().map(|p| p.id).collect();
        if let Some(def_id) = file.default_preset_id
            && !valid_ids.contains(&def_id)
        {
            file.default_preset_id = None;
        }
        file.presets = presets.to_vec();
        self.write_file(&file)
    }

    pub fn load_default_preset_id(&self, presets: &[CanvasPreset]) -> Option<Uuid> {
        let id = self.read_file().default_preset_id?;
        if presets.iter().any(|p| p.id == id) {
            Some(id)
        } else {
            let _ = self.save_default_preset_id(None);
            None
        }
    }

    pub fn save_default_preset_id(&self, id: Option<Uuid>) -> Result<()> {
        let mut file = self.read_file();
        file.default_preset_id = id;
        self.write_file(&file)
    }

    fn read_file(&self) -> CanvasPresetStoreFile {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return CanvasPresetStoreFile::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn write_file(&self, file: &CanvasPresetStoreFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(file)?;
        let tmp = self.path.with_extension(format!("tmp.{}", Uuid::new_v4()));
        {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

// =============================================================================
// 3D Mockup Presets & Transform
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MockupPreset {
    #[default]
    Flat,
    LeftTilt,
    RightTilt,
    TopView,
    IsometricLeft,
    IsometricRight,
    HeroShot,
    Dramatic,
}

impl MockupPreset {
    pub const ALL: [Self; 8] = [
        Self::Flat,
        Self::LeftTilt,
        Self::RightTilt,
        Self::TopView,
        Self::IsometricLeft,
        Self::IsometricRight,
        Self::HeroShot,
        Self::Dramatic,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::LeftTilt => "Left Tilt",
            Self::RightTilt => "Right Tilt",
            Self::TopView => "Top View",
            Self::IsometricLeft => "Isometric Left",
            Self::IsometricRight => "Isometric Right",
            Self::HeroShot => "Hero Shot",
            Self::Dramatic => "Dramatic",
        }
    }

    pub fn to_transform(self, shadow: f64) -> MockupTransform {
        match self {
            Self::Flat => MockupTransform::new(0.0, 0.0, 0.0, 0.5, 40.0, shadow),
            Self::LeftTilt => MockupTransform::new(0.0, -15.0, 0.0, 0.5, 60.0, shadow),
            Self::RightTilt => MockupTransform::new(0.0, 15.0, 0.0, 0.5, 60.0, shadow),
            Self::TopView => MockupTransform::new(15.0, 0.0, 0.0, 0.4, 60.0, shadow),
            Self::IsometricLeft => MockupTransform::new(12.0, -20.0, 0.0, 0.3, 80.0, shadow),
            Self::IsometricRight => MockupTransform::new(12.0, 20.0, 0.0, 0.3, 80.0, shadow),
            Self::HeroShot => MockupTransform::new(8.0, -25.0, 2.0, 0.25, 100.0, shadow),
            Self::Dramatic => MockupTransform::new(20.0, -30.0, 5.0, 0.2, 120.0, shadow),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockupTransform {
    pub rotation_x: f64,
    pub rotation_y: f64,
    pub rotation_z: f64,
    pub perspective: f64,
    pub padding: f64,
    pub shadow: f64,
}

impl Default for MockupTransform {
    fn default() -> Self {
        MockupPreset::Flat.to_transform(0.3)
    }
}

impl MockupTransform {
    pub fn new(
        rotation_x: f64,
        rotation_y: f64,
        rotation_z: f64,
        perspective: f64,
        padding: f64,
        shadow: f64,
    ) -> Self {
        Self {
            rotation_x: rotation_x.clamp(-45.0, 45.0),
            rotation_y: rotation_y.clamp(-45.0, 45.0),
            rotation_z: rotation_z.clamp(-180.0, 180.0),
            perspective: perspective.clamp(0.1, 1.0),
            padding: padding.max(0.0),
            shadow: shadow.clamp(0.0, 1.0),
        }
    }

    pub fn clamped(self) -> Self {
        Self::new(
            self.rotation_x,
            self.rotation_y,
            self.rotation_z,
            self.perspective,
            self.padding,
            self.shadow,
        )
    }

    pub fn shadow_offset_x(&self) -> f64 {
        self.rotation_y * 0.8
    }

    pub fn shadow_offset_y(&self) -> f64 {
        self.rotation_x * 0.5 + 8.0
    }

    pub fn shadow_radius(&self) -> f64 {
        20.0 * (1.1 - self.perspective) * self.shadow * 2.0
    }
}

// =============================================================================
// Background & Frame Rendering (Cairo + 3D Perspective Projection)
// =============================================================================

/// Renders `source` with `effects` (background gradient/wallpaper/blur/solid, padding,
/// aspect ratio, 9-way alignment, rounded corner clip, soft drop shadow) and optional
/// 3D perspective `mockup` transform.
pub fn render_background_and_frame(
    source: &RgbaImage,
    effects: &CanvasEffects,
    mockup: Option<&MockupTransform>,
) -> Result<RgbaImage> {
    if source.width() == 0 || source.height() == 0 {
        anyhow::bail!("source image cannot be empty");
    }
    if let Some(m) = mockup {
        return render_mockup_frame(source, effects, m);
    }

    let fg_size = Size::new(f64::from(source.width()), f64::from(source.height()));
    let has_bg = !matches!(effects.background, BackgroundStyle::None);
    let padding = if has_bg {
        effects.padding.max(0.0)
    } else {
        0.0
    };
    let alignment_space = if effects.alignment != ImageAlignment::Center {
        40.0
    } else {
        0.0
    };
    let total_size =
        effects
            .aspect_ratio
            .canvas_size(fg_size, padding, alignment_space, effects.orientation);
    let canvas_w = total_size.width.ceil().max(1.0) as i32;
    let canvas_h = total_size.height.ceil().max(1.0) as i32;

    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, canvas_w, canvas_h)
        .map_err(|e| anyhow::anyhow!("cairo surface failed: {e}"))?;
    {
        let cr = cairo::Context::new(&surface)
            .map_err(|e| anyhow::anyhow!("cairo context failed: {e}"))?;

        draw_background_to_cairo(&cr, effects, f64::from(canvas_w), f64::from(canvas_h))?;

        let origin = effects
            .alignment
            .destination_origin(fg_size, Size::new(f64::from(canvas_w), f64::from(canvas_h)));
        let image_rect = Rect::new(origin.x, origin.y, fg_size.width, fg_size.height);

        let shadow_opacity = if has_bg {
            effects.shadow.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if shadow_opacity > 0.0 {
            draw_soft_shadow_outside_silhouette(
                &cr,
                image_rect,
                Rect::new(0.0, 0.0, f64::from(canvas_w), f64::from(canvas_h)),
                effects.corner_radius,
                shadow_opacity,
                CANVAS_DEFAULT_SHADOW_RADIUS,
                CANVAS_DEFAULT_SHADOW_OFFSET_X,
                CANVAS_DEFAULT_SHADOW_OFFSET_Y,
            )?;
        }

        cr.save()?;
        if effects.corner_radius > 0.0 {
            cairo_rounded_rect_path(&cr, image_rect, effects.corner_radius);
            cr.clip();
        }
        let src_surf = rgba_to_cairo_surface(source)?;
        cr.set_source_surface(&src_surf, image_rect.x, image_rect.y)?;
        cr.paint()?;
        cr.restore()?;
    }

    cairo_surface_to_rgba(&mut surface)
}

pub(crate) fn draw_background_to_cairo(
    cr: &cairo::Context,
    effects: &CanvasEffects,
    width: f64,
    height: f64,
) -> Result<()> {
    let rect = Rect::new(0.0, 0.0, width, height);
    match &effects.background {
        BackgroundStyle::None => {}
        BackgroundStyle::Gradient(preset) => {
            let [c0, c1] = preset.colors();
            let grad = cairo::LinearGradient::new(0.0, 0.0, width, height);
            grad.add_color_stop_rgba(0.0, c0.r, c0.g, c0.b, c0.a);
            grad.add_color_stop_rgba(1.0, c1.r, c1.g, c1.b, c1.a);
            cr.set_source(&grad)?;
            cr.rectangle(0.0, 0.0, width, height);
            cr.fill()?;
        }
        BackgroundStyle::SolidColor(color) => {
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.rectangle(0.0, 0.0, width, height);
            cr.fill()?;
            if effects.is_blurred_background_active() {
                draw_blurred_tint(cr, effects.blur_effect, rect)?;
            }
        }
        BackgroundStyle::Wallpaper(path) => {
            let prefer_blurred = effects.is_blurred_background_active();
            if let Ok(img) = load_wallpaper_rgba(path, effects.blur_effect, prefer_blurred) {
                paint_cover_image(cr, &img, width, height)?;
                if prefer_blurred {
                    draw_blurred_tint(cr, effects.blur_effect, rect)?;
                }
            }
        }
        BackgroundStyle::Blurred(path) => {
            if let Ok(img) = load_wallpaper_rgba(path, effects.blur_effect, true) {
                paint_cover_image(cr, &img, width, height)?;
                draw_blurred_tint(cr, effects.blur_effect, rect)?;
            }
        }
    }
    Ok(())
}

fn draw_blurred_tint(
    cr: &cairo::Context,
    effect: BlurredBackgroundEffect,
    rect: Rect,
) -> Result<()> {
    let alpha = effect.tint_opacity();
    if alpha <= 0.0 {
        return Ok(());
    }
    let c = effect.tint_color();
    cr.save()?;
    cr.set_source_rgba(c.r, c.g, c.b, alpha);
    cr.rectangle(rect.x, rect.y, rect.width, rect.height);
    cr.fill()?;
    cr.restore()?;
    Ok(())
}

fn paint_cover_image(cr: &cairo::Context, img: &RgbaImage, width: f64, height: f64) -> Result<()> {
    let iw = f64::from(img.width().max(1));
    let ih = f64::from(img.height().max(1));
    let scale = (width / iw).max(height / ih);
    let draw_w = iw * scale;
    let draw_h = ih * scale;
    let ox = (width - draw_w) * 0.5;
    let oy = (height - draw_h) * 0.5;

    let surf = rgba_to_cairo_surface(img)?;
    cr.save()?;
    cr.rectangle(0.0, 0.0, width, height);
    cr.clip();
    cr.translate(ox, oy);
    cr.scale(scale, scale);
    cr.set_source_surface(&surf, 0.0, 0.0)?;
    cr.paint()?;
    cr.restore()?;
    Ok(())
}

fn load_wallpaper_rgba(
    path: &Path,
    effect: BlurredBackgroundEffect,
    prefer_blurred: bool,
) -> Result<RgbaImage> {
    let dyn_img = image::open(path)
        .with_context(|| format!("failed to open wallpaper {}", path.display()))?;
    let mut rgba = dyn_img.to_rgba8();
    if prefer_blurred {
        rgba = apply_blur_and_color_effect(&rgba, effect);
    }
    Ok(rgba)
}

fn apply_blur_and_color_effect(src: &RgbaImage, effect: BlurredBackgroundEffect) -> RgbaImage {
    // Downscale slightly for fast high-radius blur when huge, then upsample if needed
    let (w, h) = src.dimensions();
    let max_dim = w.max(h);
    let scale = if max_dim > 1024 {
        1024.0 / f64::from(max_dim)
    } else {
        1.0
    };
    let working = if scale < 1.0 {
        let nw = (f64::from(w) * scale).round().max(1.0) as u32;
        let nh = (f64::from(h) * scale).round().max(1.0) as u32;
        image::imageops::resize(src, nw, nh, image::imageops::FilterType::Triangle)
    } else {
        src.clone()
    };

    let radius = (effect.blur_radius() * scale).max(1.0);
    let mut blurred = gaussian_blur_rgba(&working, radius);
    let sat = effect.saturation();
    let bright = effect.brightness();
    if (sat - 1.0).abs() > 1e-4 || bright.abs() > 1e-4 {
        for px in blurred.pixels_mut() {
            let mut r = f64::from(px[0]) / 255.0;
            let mut g = f64::from(px[1]) / 255.0;
            let mut b = f64::from(px[2]) / 255.0;
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            r = luma + (r - luma) * sat + bright;
            g = luma + (g - luma) * sat + bright;
            b = luma + (b - luma) * sat + bright;
            px[0] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
            px[1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
            px[2] = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    if scale < 1.0 {
        image::imageops::resize(&blurred, w, h, image::imageops::FilterType::Triangle)
    } else {
        blurred
    }
}

/// Draws a blurred silhouette drop shadow outside `image_rect` without painting under
/// transparent pixels of `image_rect`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_soft_shadow_outside_silhouette(
    cr: &cairo::Context,
    image_rect: Rect,
    canvas_rect: Rect,
    corner_radius: f64,
    opacity: f64,
    blur_radius: f64,
    offset_x: f64,
    offset_y: f64,
) -> Result<()> {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 || image_rect.width <= 0.0 || image_rect.height <= 0.0 {
        return Ok(());
    }

    let cw = canvas_rect.width.ceil().max(1.0) as u32;
    let ch = canvas_rect.height.ceil().max(1.0) as u32;

    // Rasterize silhouette mask at a capped resolution for fast Gaussian shadow blur.
    let pad = (blur_radius * 2.5).ceil() + offset_x.abs() + offset_y.abs();
    let shadow_rect = Rect::new(
        (image_rect.x + offset_x - pad).max(0.0),
        (image_rect.y + offset_y - pad).max(0.0),
        (image_rect.width + pad * 2.0).min(f64::from(cw)),
        (image_rect.height + pad * 2.0).min(f64::from(ch)),
    );
    let mask_w = shadow_rect.width.ceil().max(1.0) as u32;
    let mask_h = shadow_rect.height.ceil().max(1.0) as u32;

    let mut mask_surf =
        cairo::ImageSurface::create(cairo::Format::ARgb32, mask_w as i32, mask_h as i32)
            .map_err(|e| anyhow::anyhow!("shadow mask surface failed: {e}"))?;
    {
        let mcr = cairo::Context::new(&mask_surf)
            .map_err(|e| anyhow::anyhow!("shadow mask context failed: {e}"))?;
        let local_rect = Rect::new(
            image_rect.x + offset_x - shadow_rect.x,
            image_rect.y + offset_y - shadow_rect.y,
            image_rect.width,
            image_rect.height,
        );
        cairo_rounded_rect_path(&mcr, local_rect, corner_radius);
        mcr.set_source_rgba(0.0, 0.0, 0.0, opacity);
        mcr.fill()?;
    }
    let mask_rgba = cairo_surface_to_rgba(&mut mask_surf)?;
    let blurred = if blur_radius > 0.5 {
        gaussian_blur_rgba(&mask_rgba, blur_radius * 0.65)
    } else {
        mask_rgba
    };
    let blurred_surf = rgba_to_cairo_surface(&blurred)?;

    cr.save()?;
    cr.set_fill_rule(cairo::FillRule::EvenOdd);
    cr.rectangle(
        canvas_rect.x,
        canvas_rect.y,
        canvas_rect.width,
        canvas_rect.height,
    );
    cairo_rounded_rect_path(cr, image_rect, corner_radius);
    cr.clip();
    cr.set_fill_rule(cairo::FillRule::Winding);
    cr.set_source_surface(&blurred_surf, shadow_rect.x, shadow_rect.y)?;
    cr.paint()?;
    cr.restore()?;
    Ok(())
}

// =============================================================================
// 3D Mockup Perspective Projection
// =============================================================================

fn render_mockup_frame(
    source: &RgbaImage,
    effects: &CanvasEffects,
    mockup: &MockupTransform,
) -> Result<RgbaImage> {
    let m = mockup.clamped();
    let iw = f64::from(source.width());
    let ih = f64::from(source.height());

    // First apply corner radius clip onto source card if requested
    let card = if effects.corner_radius > 0.0 {
        let mut surf = cairo::ImageSurface::create(
            cairo::Format::ARgb32,
            source.width() as i32,
            source.height() as i32,
        )
        .map_err(|e| anyhow::anyhow!("mockup card surface failed: {e}"))?;
        {
            let cr = cairo::Context::new(&surf)
                .map_err(|e| anyhow::anyhow!("mockup card context failed: {e}"))?;
            cairo_rounded_rect_path(&cr, Rect::new(0.0, 0.0, iw, ih), effects.corner_radius);
            cr.clip();
            let s = rgba_to_cairo_surface(source)?;
            cr.set_source_surface(&s, 0.0, 0.0)?;
            cr.paint()?;
        }
        cairo_surface_to_rgba(&mut surf)?
    } else {
        source.clone()
    };

    // Apply 3D rotations (Y -> X -> Z) + perspective projection around image center
    let projected = project_3d_card(&card, &m);

    let has_bg = !matches!(effects.background, BackgroundStyle::None);
    let padding = if has_bg {
        m.padding.max(effects.padding)
    } else {
        m.padding
    };
    let extra = padding * 2.0 + 100.0;
    let total_w = (iw + extra)
        .max(f64::from(projected.width()) + padding)
        .ceil() as i32;
    let total_h = (ih + extra)
        .max(f64::from(projected.height()) + padding)
        .ceil() as i32;

    let mut canvas = cairo::ImageSurface::create(cairo::Format::ARgb32, total_w, total_h)
        .map_err(|e| anyhow::anyhow!("mockup canvas surface failed: {e}"))?;
    {
        let cr = cairo::Context::new(&canvas)
            .map_err(|e| anyhow::anyhow!("mockup canvas context failed: {e}"))?;
        draw_background_to_cairo(&cr, effects, f64::from(total_w), f64::from(total_h))?;

        let ox = (f64::from(total_w) - f64::from(projected.width())) * 0.5;
        let oy = (f64::from(total_h) - f64::from(projected.height())) * 0.5;

        // Cast drop shadow using projected alpha silhouette
        let shadow_alpha = m.shadow.clamp(0.0, 1.0);
        if shadow_alpha > 0.0 {
            let mut shadow_img = RgbaImage::new(projected.width(), projected.height());
            for (dst, src) in shadow_img.pixels_mut().zip(projected.pixels()) {
                let a = ((f64::from(src[3]) / 255.0) * shadow_alpha * 255.0).round() as u8;
                *dst = Rgba([0, 0, 0, a]);
            }
            let s_blur = m.shadow_radius().clamp(1.0, 48.0);
            let blurred_shadow = gaussian_blur_rgba(&shadow_img, s_blur * 0.5);
            let shadow_surf = rgba_to_cairo_surface(&blurred_shadow)?;
            cr.set_source_surface(
                &shadow_surf,
                ox + m.shadow_offset_x(),
                oy + m.shadow_offset_y(),
            )?;
            cr.paint()?;
        }

        let card_surf = rgba_to_cairo_surface(&projected)?;
        cr.set_source_surface(&card_surf, ox, oy)?;
        cr.paint()?;
    }

    cairo_surface_to_rgba(&mut canvas)
}

fn project_3d_card(card: &RgbaImage, m: &MockupTransform) -> RgbaImage {
    let w = f64::from(card.width());
    let h = f64::from(card.height());
    let cx = w * 0.5;
    let cy = h * 0.5;

    let ry = m.rotation_y.to_radians();
    let rx = m.rotation_x.to_radians();
    let rz = m.rotation_z.to_radians();
    let d = (w.max(h) / m.perspective.max(0.1)).max(200.0);

    // Rotation order: Y -> X -> Z
    let (sy, cy_r) = ry.sin_cos();
    let (sx, cx_r) = rx.sin_cos();
    let (sz, cz_r) = rz.sin_cos();

    // Forward 3x3 rotation matrix R = Rz * Rx * Ry
    let r_y = [[cy_r, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy_r]];
    let r_x = [[1.0, 0.0, 0.0], [0.0, cx_r, -sx], [0.0, sx, cx_r]];
    let r_z = [[cz_r, -sz, 0.0], [sz, cz_r, 0.0], [0.0, 0.0, 1.0]];
    let rx_ry = mat3_mul(r_x, r_y);
    let rot = mat3_mul(r_z, rx_ry);

    let project_pt = |u: f64, v: f64| -> (f64, f64) {
        let lx = u - cx;
        let ly = v - cy;
        let px = rot[0][0] * lx + rot[0][1] * ly;
        let py = rot[1][0] * lx + rot[1][1] * ly;
        let pz = rot[2][0] * lx + rot[2][1] * ly;
        let denom = (1.0 - pz / d).max(0.15);
        (px / denom, py / denom)
    };

    let corners = [
        project_pt(0.0, 0.0),
        project_pt(w, 0.0),
        project_pt(w, h),
        project_pt(0.0, h),
    ];
    let min_x = corners.iter().map(|c| c.0).fold(f64::MAX, f64::min).floor();
    let max_x = corners.iter().map(|c| c.0).fold(f64::MIN, f64::max).ceil();
    let min_y = corners.iter().map(|c| c.1).fold(f64::MAX, f64::min).floor();
    let max_y = corners.iter().map(|c| c.1).fold(f64::MIN, f64::max).ceil();

    let out_w = (max_x - min_x).clamp(1.0, 8192.0) as u32;
    let out_h = (max_y - min_y).clamp(1.0, 8192.0) as u32;

    // Inverse mapping: for screen pixel (sx, sy) centered at (sx + min_x, sy + min_y),
    // ray through (sx, sy, 0) from camera (0, 0, d) intersects rotated card plane where z_local = 0!
    // Plane normal in world space = rot * [0, 0, 1]^T = [rot[0][2], rot[1][2], rot[2][2]]
    // Point on plane in world space p = X * R[:,0] + Y * R[:,1], so p = k * [x_s, y_s, -d] + [0, 0, d]
    // Solving dot(p, R[:,2]) = 0 => k = d * R[2][2] / (x_s * R[0][2] + y_s * R[1][2] - d * R[2][2])?
    // Wait: using perspective projection x_s = px / (1 - pz / d) => px = x_s * (d - pz) / d, py = y_s * (d - pz) / d.
    // Since [px, py, pz]^T = R * [lx, ly, 0]^T, we have R^T * [px, py, pz]^T has 3rd component = 0:
    // r02*px + r12*py + r22*pz = 0.
    // Substitute px = x_s*(1 - pz/d), py = y_s*(1 - pz/d):
    // (1 - pz/d)*(r02*x_s + r12*y_s) + r22*pz = 0
    // Let A = r02*x_s + r12*y_s. Then A - A*pz/d + r22*pz = 0 => pz*(r22 - A/d) = -A => pz = -A / (r22 - A/d) = A*d / (A - r22*d).
    // And factor = 1 - pz/d = r22*d / (r22*d - A).
    let r02 = rot[0][2];
    let r12 = rot[1][2];
    let r22 = rot[2][2];

    let mut out = RgbaImage::new(out_w, out_h);
    let src_w = card.width() as i32;
    let src_h = card.height() as i32;

    for oy in 0..out_h {
        let y_s = f64::from(oy) + min_y;
        for ox in 0..out_w {
            let x_s = f64::from(ox) + min_x;
            let a_val = r02 * x_s + r12 * y_s;
            let denom = r22 * d - a_val;
            if denom.abs() < 1e-6 {
                continue;
            }
            let factor = (r22 * d) / denom;
            let px = x_s * factor;
            let py = y_s * factor;
            let pz = d * (1.0 - factor);

            // [lx, ly, 0]^T = R^T * [px, py, pz]^T
            let lx = rot[0][0] * px + rot[1][0] * py + rot[2][0] * pz;
            let ly = rot[0][1] * px + rot[1][1] * py + rot[2][1] * pz;
            let u = lx + cx;
            let v = ly + cy;
            if u < -0.5 || u > w - 0.5 || v < -0.5 || v > h - 0.5 {
                continue;
            }
            let sample = sample_bilinear_rgba(card, src_w, src_h, u, v);
            out.put_pixel(ox, oy, sample);
        }
    }
    out
}

fn mat3_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

fn sample_bilinear_rgba(img: &RgbaImage, w: i32, h: i32, u: f64, v: f64) -> Rgba<u8> {
    let x0 = u.floor() as i32;
    let y0 = v.floor() as i32;
    let fx = u - f64::from(x0);
    let fy = v - f64::from(y0);

    let get = |x: i32, y: i32| -> [f64; 4] {
        if x < 0 || y < 0 || x >= w || y >= h {
            return [0.0; 4];
        }
        let p = img.get_pixel(x as u32, y as u32);
        let a = f64::from(p[3]) / 255.0;
        [
            (f64::from(p[0]) / 255.0) * a,
            (f64::from(p[1]) / 255.0) * a,
            (f64::from(p[2]) / 255.0) * a,
            a,
        ]
    };

    let c00 = get(x0, y0);
    let c10 = get(x0 + 1, y0);
    let c01 = get(x0, y0 + 1);
    let c11 = get(x0 + 1, y0 + 1);

    let mut premul = [0.0; 4];
    for i in 0..4 {
        let top = c00[i] * (1.0 - fx) + c10[i] * fx;
        let bot = c01[i] * (1.0 - fx) + c11[i] * fx;
        premul[i] = top * (1.0 - fy) + bot * fy;
    }
    let a = premul[3].clamp(0.0, 1.0);
    if a <= 1e-4 {
        return Rgba([0, 0, 0, 0]);
    }
    Rgba([
        ((premul[0] / a).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((premul[1] / a).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((premul[2] / a).clamp(0.0, 1.0) * 255.0).round() as u8,
        (a * 255.0).round() as u8,
    ])
}

/// Separable Gaussian blur over an `RgbaImage` (clamped edge sampling, premultiplied alpha).
pub(crate) fn gaussian_blur_rgba(src: &RgbaImage, radius: f64) -> RgbaImage {
    let w = src.width() as usize;
    let h = src.height() as usize;
    if w == 0 || h == 0 || radius <= 0.1 {
        return src.clone();
    }
    let sigma = (radius * 0.5).max(0.5);
    let k_rad = (sigma * 2.5).ceil() as isize;
    let k_len = (k_rad * 2 + 1) as usize;
    let mut kernel = vec![0.0f32; k_len];
    let mut k_sum = 0.0f32;
    let two_s2 = 2.0 * sigma * sigma;
    for (idx, val) in kernel.iter_mut().enumerate() {
        let d = idx as isize - k_rad;
        let g = (-(d * d) as f64 / two_s2).exp() as f32;
        *val = g;
        k_sum += g;
    }
    for v in &mut kernel {
        *v /= k_sum;
    }

    let raw = src.as_raw();
    let mut temp = vec![0.0f32; w * h * 4];
    for y in 0..h {
        let row_off = y * w * 4;
        for x in 0..w {
            let (mut sr, mut sg, mut sb, mut sa) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (ki, &kw) in kernel.iter().enumerate() {
                let sx = (x as isize + ki as isize - k_rad).clamp(0, w as isize - 1) as usize;
                let off = row_off + sx * 4;
                let a = f32::from(raw[off + 3]) / 255.0;
                sr += (f32::from(raw[off]) / 255.0) * a * kw;
                sg += (f32::from(raw[off + 1]) / 255.0) * a * kw;
                sb += (f32::from(raw[off + 2]) / 255.0) * a * kw;
                sa += a * kw;
            }
            let out_off = row_off + x * 4;
            temp[out_off] = sr;
            temp[out_off + 1] = sg;
            temp[out_off + 2] = sb;
            temp[out_off + 3] = sa;
        }
    }

    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let (mut sr, mut sg, mut sb, mut sa) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (ki, &kw) in kernel.iter().enumerate() {
                let sy = (y as isize + ki as isize - k_rad).clamp(0, h as isize - 1) as usize;
                let off = (sy * w + x) * 4;
                sr += temp[off] * kw;
                sg += temp[off + 1] * kw;
                sb += temp[off + 2] * kw;
                sa += temp[off + 3] * kw;
            }
            let out_off = (y * w + x) * 4;
            let a_clamped = sa.clamp(0.0, 1.0);
            if a_clamped > 1e-4 {
                out[out_off] = ((sr / a_clamped).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[out_off + 1] = ((sg / a_clamped).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[out_off + 2] = ((sb / a_clamped).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[out_off + 3] = (a_clamped * 255.0).round() as u8;
            }
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, out).unwrap_or_else(|| src.clone())
}
