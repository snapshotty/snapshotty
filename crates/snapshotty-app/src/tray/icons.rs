//! Cairo-drawn StatusNotifierItem icons (five built-in glyph styles + a custom PNG) with
//! paused / OCR / CLI badges. While a recording is active (or paused) the whole button sits on a solid
//! red background so it is obvious at a glance that the screen is being recorded.
//!
//! Everything in this module is pure drawing code that never touches GTK, so it is safe to run on the
//! tray / ticker threads.

use cairo::{Context, FillRule, Format, ImageSurface, LineCap, LineJoin, Operator};
use image::RgbaImage;
use snapshotty_config::MenuBarIconStyle;
use std::f64::consts::PI;
use std::path::Path;
use std::time::SystemTime;

/// Pixel sizes advertised to the StatusNotifier host.
pub const ICON_SIZES: [i32; 3] = [22, 32, 48];

/// Overlay drawn in the bottom-right corner of the glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconBadge {
    None,
    Recording,
    Paused,
    Ocr,
    Cli,
}

impl IconBadge {
    /// Badge priority: recording > paused > OCR > CLI.
    pub fn from_flags(recording: bool, paused: bool, ocr: bool, cli: bool) -> Self {
        if recording && paused {
            Self::Paused
        } else if recording {
            Self::Recording
        } else if ocr {
            Self::Ocr
        } else if cli {
            Self::Cli
        } else {
            Self::None
        }
    }
}

/// Cached decode of the user's custom menu-bar PNG, invalidated by modification time.
#[derive(Default)]
pub struct CustomIconCache {
    stamp: Option<(std::path::PathBuf, Option<SystemTime>)>,
    image: Option<RgbaImage>,
}

impl CustomIconCache {
    /// Returns the modification time currently on disk (or `None` when the file is missing).
    pub fn mtime_of(path: &Path) -> Option<SystemTime> {
        std::fs::metadata(path).and_then(|m| m.modified()).ok()
    }

    /// Loads (or reuses) the decoded custom icon for `path`.
    pub fn get(&mut self, path: &Path) -> Option<&RgbaImage> {
        let mtime = Self::mtime_of(path);
        let stamp = (path.to_path_buf(), mtime);
        if self.stamp.as_ref() != Some(&stamp) {
            self.image = if mtime.is_some() {
                image::open(path).ok().map(|img| img.to_rgba8())
            } else {
                None
            };
            self.stamp = Some(stamp);
        }
        self.image.as_ref()
    }
}

/// Renders the icon for `style` at `size` px, falling back to the default glyph when the custom image is
/// unavailable.
pub fn render_icon(
    style: MenuBarIconStyle,
    badge: IconBadge,
    custom: Option<&RgbaImage>,
    size: i32,
) -> ksni::Icon {
    let size = size.max(8);
    let mut surface = ImageSurface::create(Format::ARgb32, size, size)
        .expect("cairo image surface for tray icon");

    let drew_custom = match (style, custom) {
        (MenuBarIconStyle::Custom, Some(img)) => blit_custom(&mut surface, img, size),
        _ => false,
    };

    if let Ok(cr) = Context::new(&surface) {
        if !drew_custom {
            let glyph_style = match style {
                MenuBarIconStyle::Custom => MenuBarIconStyle::Default,
                other => other,
            };
            draw_glyph(&cr, glyph_style, size as f64);
        }
        if matches!(badge, IconBadge::Recording | IconBadge::Paused) {
            draw_recording_background(&cr, size as f64);
        }
        draw_badge(&cr, badge, size as f64);
    }
    drop_context_and_export(surface, size)
}

/// Glyph for the stand-alone recording control tray items (used when the GNOME Shell extension cannot
/// place its own panel buttons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlGlyph {
    Pause,
    Resume,
    Stop,
}

/// Renders a pause / resume / stop control icon at `size` px.
pub fn render_control_icon(glyph: ControlGlyph, size: i32) -> ksni::Icon {
    let size = size.max(8);
    let surface = ImageSurface::create(Format::ARgb32, size, size)
        .expect("cairo image surface for tray icon");
    if let Ok(cr) = Context::new(&surface) {
        let u = size as f64 / 22.0;
        cr.scale(u, u);
        // Dark outline pass then the fill, matching the main glyphs.
        for (ink, grow) in [((0.0, 0.0, 0.0, 0.42), 0.85), ((1.0, 1.0, 1.0, 1.0), 0.0)] {
            let (r, g, b, a) = match (glyph, grow > 0.0) {
                (ControlGlyph::Stop, false) => {
                    (RECORDING_RED.0, RECORDING_RED.1, RECORDING_RED.2, 1.0)
                }
                _ => ink,
            };
            cr.set_source_rgba(r, g, b, a);
            match glyph {
                ControlGlyph::Pause => {
                    rounded_rect(
                        &cr,
                        5.0 - grow,
                        4.0 - grow,
                        4.2 + grow * 2.0,
                        14.0 + grow * 2.0,
                        1.2,
                    );
                    rounded_rect(
                        &cr,
                        12.8 - grow,
                        4.0 - grow,
                        4.2 + grow * 2.0,
                        14.0 + grow * 2.0,
                        1.2,
                    );
                }
                ControlGlyph::Resume => {
                    cr.move_to(6.0 - grow, 3.6 - grow * 1.4);
                    cr.line_to(18.2 + grow * 1.6, 11.0);
                    cr.line_to(6.0 - grow, 18.4 + grow * 1.4);
                    cr.close_path();
                }
                ControlGlyph::Stop => {
                    rounded_rect(
                        &cr,
                        4.0 - grow,
                        4.0 - grow,
                        14.0 + grow * 2.0,
                        14.0 + grow * 2.0,
                        2.4,
                    );
                }
            }
            let _ = cr.fill();
        }
    }
    drop_context_and_export(surface, size)
}

/// Red fill used for the whole button while recording.
const RECORDING_RED: (f64, f64, f64) = (0.93, 0.20, 0.22);

/// Paints a red rounded square *behind* whatever is already on the surface (glyph or custom image), so
/// the button turns red during any kind of recording.
fn draw_recording_background(cr: &Context, size: f64) {
    let _ = cr.save();
    cr.set_operator(Operator::DestOver);
    cr.set_source_rgb(RECORDING_RED.0, RECORDING_RED.1, RECORDING_RED.2);
    let inset = size * 0.02;
    rounded_rect(
        cr,
        inset,
        inset,
        size - inset * 2.0,
        size - inset * 2.0,
        size * 0.26,
    );
    let _ = cr.fill();
    let _ = cr.restore();
}

fn drop_context_and_export(mut surface: ImageSurface, size: i32) -> ksni::Icon {
    surface.flush();
    let stride = surface.stride() as usize;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    if let Ok(data) = surface.data() {
        for y in 0..size as usize {
            let row = &data[y * stride..y * stride + size as usize * 4];
            for px in row.as_chunks::<4>().0 {
                let v = u32::from_ne_bytes([px[0], px[1], px[2], px[3]]);
                let a = (v >> 24) & 0xFF;
                let (mut r, mut g, mut b) = ((v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF);
                if a > 0 && a < 255 {
                    r = (r * 255 / a).min(255);
                    g = (g * 255 / a).min(255);
                    b = (b * 255 / a).min(255);
                }
                out.extend_from_slice(&[a as u8, r as u8, g as u8, b as u8]);
            }
        }
    }
    ksni::Icon {
        width: size,
        height: size,
        data: out,
    }
}

fn blit_custom(surface: &mut ImageSurface, img: &RgbaImage, size: i32) -> bool {
    if img.width() == 0 || img.height() == 0 {
        return false;
    }
    let resized = image::imageops::resize(
        img,
        size as u32,
        size as u32,
        image::imageops::FilterType::Lanczos3,
    );
    // `resize` stretches; preserve aspect ratio by fitting inside the square instead.
    let (w, h) = (img.width() as f64, img.height() as f64);
    let scale = (size as f64 / w).min(size as f64 / h);
    let (tw, th) = (
        ((w * scale).round() as u32).clamp(1, size as u32),
        ((h * scale).round() as u32).clamp(1, size as u32),
    );
    let fitted = if (tw, th) == (size as u32, size as u32) {
        resized
    } else {
        image::imageops::resize(img, tw, th, image::imageops::FilterType::Lanczos3)
    };
    let (ox, oy) = (
        (size as u32 - fitted.width()) / 2,
        (size as u32 - fitted.height()) / 2,
    );

    let stride = surface.stride() as usize;
    let Ok(mut data) = surface.data() else {
        return false;
    };
    for (x, y, px) in fitted.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let (pr, pg, pb) = (
            (r as u32 * a as u32 / 255) as u8,
            (g as u32 * a as u32 / 255) as u8,
            (b as u32 * a as u32 / 255) as u8,
        );
        let v = ((a as u32) << 24) | ((pr as u32) << 16) | ((pg as u32) << 8) | pb as u32;
        let off = (y + oy) as usize * stride + (x + ox) as usize * 4;
        data[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    }
    true
}

// -----------------------------------------------------------------------------
// Glyphs
// -----------------------------------------------------------------------------

fn draw_glyph(cr: &Context, style: MenuBarIconStyle, size: f64) {
    let u = size / 22.0;
    // Pass 1: soft dark outline so the glyph reads on light panels; pass 2: the white glyph itself.
    let _ = cr.save();
    cr.scale(u, u);
    paint_glyph(cr, style, (0.0, 0.0, 0.0, 0.42), 1.7);
    paint_glyph(cr, style, (1.0, 1.0, 1.0, 1.0), 0.0);
    let _ = cr.restore();
}

fn paint_glyph(cr: &Context, style: MenuBarIconStyle, ink: (f64, f64, f64, f64), extra: f64) {
    cr.set_source_rgba(ink.0, ink.1, ink.2, ink.3);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    let lw = 1.8 + extra;

    match style {
        MenuBarIconStyle::Default | MenuBarIconStyle::Custom => {
            // Four viewfinder corner brackets + centre dot.
            cr.set_line_width(lw);
            let (lo, hi, arm) = (3.2, 18.8, 5.6);
            for (cx, cy, dx, dy) in [
                (lo, lo, 1.0, 1.0),
                (hi, lo, -1.0, 1.0),
                (lo, hi, 1.0, -1.0),
                (hi, hi, -1.0, -1.0),
            ] {
                cr.move_to(cx, cy + dy * arm);
                cr.line_to(cx, cy);
                cr.line_to(cx + dx * arm, cy);
                let _ = cr.stroke();
            }
            cr.arc(11.0, 11.0, 3.0 + extra / 2.0, 0.0, 2.0 * PI);
            let _ = cr.fill();
        }
        MenuBarIconStyle::CameraViewfinder => {
            cr.set_line_width(lw);
            rounded_rect(cr, 2.6, 6.6, 16.8, 12.0, 2.6);
            let _ = cr.stroke();
            cr.move_to(7.6, 6.6);
            cr.line_to(8.9, 4.0);
            cr.line_to(13.1, 4.0);
            cr.line_to(14.4, 6.6);
            let _ = cr.stroke();
            cr.arc(11.0, 12.6, 3.4, 0.0, 2.0 * PI);
            let _ = cr.stroke();
        }
        MenuBarIconStyle::CameraFill => {
            cr.set_line_width(extra.max(0.0));
            cr.set_fill_rule(FillRule::EvenOdd);
            rounded_rect(cr, 2.4, 6.4, 17.2, 12.6, 2.8);
            cr.new_sub_path();
            cr.arc(11.0, 12.7, 3.5, 0.0, 2.0 * PI);
            if extra > 0.0 {
                let _ = cr.fill_preserve();
                let _ = cr.stroke();
            } else {
                let _ = cr.fill();
            }
            // top bump
            cr.move_to(7.2, 6.8);
            cr.line_to(8.7, 3.9);
            cr.line_to(13.3, 3.9);
            cr.line_to(14.8, 6.8);
            cr.close_path();
            if extra > 0.0 {
                let _ = cr.fill_preserve();
                let _ = cr.stroke();
            } else {
                let _ = cr.fill();
            }
        }
        MenuBarIconStyle::Scissors => {
            cr.set_line_width(lw);
            cr.arc(6.0, 16.4, 2.7, 0.0, 2.0 * PI);
            let _ = cr.stroke();
            cr.arc(16.0, 16.4, 2.7, 0.0, 2.0 * PI);
            let _ = cr.stroke();
            cr.move_to(7.5, 14.1);
            cr.line_to(16.6, 3.4);
            let _ = cr.stroke();
            cr.move_to(14.5, 14.1);
            cr.line_to(5.4, 3.4);
            let _ = cr.stroke();
        }
        MenuBarIconStyle::PhotoOnRectangle => {
            cr.set_line_width(lw);
            rounded_rect(cr, 2.6, 3.6, 16.8, 14.8, 2.6);
            let _ = cr.stroke();
            cr.arc(7.6, 8.6, 1.7 + extra / 2.0, 0.0, 2.0 * PI);
            let _ = cr.fill();
            cr.move_to(3.8, 16.4);
            cr.line_to(8.6, 11.6);
            cr.line_to(12.0, 15.0);
            cr.line_to(14.6, 12.4);
            cr.line_to(18.2, 16.0);
            let _ = cr.stroke();
        }
    }
}

fn rounded_rect(cr: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

// -----------------------------------------------------------------------------
// Badges
// -----------------------------------------------------------------------------

fn draw_badge(cr: &Context, badge: IconBadge, size: f64) {
    // Recording is shown by the red background itself; no corner badge needed.
    if matches!(badge, IconBadge::None | IconBadge::Recording) {
        return;
    }
    let (cx, cy, r) = (size * 0.745, size * 0.745, size * 0.255);
    let color = match badge {
        IconBadge::Recording => RECORDING_RED,
        IconBadge::Paused => (0.98, 0.69, 0.10),
        IconBadge::Ocr => (0.55, 0.36, 0.96),
        IconBadge::Cli => (0.23, 0.51, 0.96),
        IconBadge::None => return,
    };
    // Dark halo for contrast.
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
    cr.arc(cx, cy, r + size * 0.07, 0.0, 2.0 * PI);
    let _ = cr.fill();
    cr.set_source_rgb(color.0, color.1, color.2);
    cr.arc(cx, cy, r, 0.0, 2.0 * PI);
    let _ = cr.fill();

    cr.set_source_rgba(1.0, 1.0, 1.0, 0.97);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    let lw = (size * 0.075).max(1.0);
    cr.set_line_width(lw);
    match badge {
        IconBadge::Paused => {
            let (bw, bh) = (size * 0.065, r * 1.15);
            cr.rectangle(cx - bw * 1.45, cy - bh / 2.0, bw, bh);
            cr.rectangle(cx + bw * 0.45, cy - bh / 2.0, bw, bh);
            let _ = cr.fill();
        }
        IconBadge::Ocr => {
            let half = r * 0.5;
            cr.move_to(cx - half, cy - half * 0.8);
            cr.line_to(cx + half, cy - half * 0.8);
            cr.move_to(cx, cy - half * 0.8);
            cr.line_to(cx, cy + half);
            let _ = cr.stroke();
        }
        IconBadge::Cli => {
            let half = r * 0.42;
            cr.move_to(cx - half * 0.7, cy - half);
            cr.line_to(cx + half * 0.8, cy);
            cr.line_to(cx - half * 0.7, cy + half);
            let _ = cr.stroke();
        }
        IconBadge::Recording | IconBadge::None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLES: [MenuBarIconStyle; 6] = [
        MenuBarIconStyle::Default,
        MenuBarIconStyle::CameraViewfinder,
        MenuBarIconStyle::CameraFill,
        MenuBarIconStyle::Scissors,
        MenuBarIconStyle::PhotoOnRectangle,
        MenuBarIconStyle::Custom,
    ];

    fn visible_pixels(icon: &ksni::Icon) -> usize {
        icon.data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 0)
            .count()
    }

    #[test]
    fn every_style_renders_expected_dimensions_with_visible_pixels() {
        for style in STYLES {
            for size in ICON_SIZES {
                let icon = render_icon(style, IconBadge::None, None, size);
                assert_eq!(icon.width, size);
                assert_eq!(icon.height, size);
                assert_eq!(icon.data.len(), (size * size * 4) as usize);
                assert!(visible_pixels(&icon) > 10, "{style:?} at {size}px is blank");
            }
        }
    }

    #[test]
    fn badges_change_the_pixels_and_follow_priority() {
        let plain = render_icon(MenuBarIconStyle::Default, IconBadge::None, None, 32);
        for badge in [
            IconBadge::Recording,
            IconBadge::Paused,
            IconBadge::Ocr,
            IconBadge::Cli,
        ] {
            let badged = render_icon(MenuBarIconStyle::Default, badge, None, 32);
            assert_ne!(plain.data, badged.data, "{badge:?} must be visible");
        }
        assert_eq!(
            IconBadge::from_flags(true, true, true, true),
            IconBadge::Paused
        );
        assert_eq!(
            IconBadge::from_flags(true, false, true, true),
            IconBadge::Recording
        );
        assert_eq!(
            IconBadge::from_flags(false, false, true, true),
            IconBadge::Ocr
        );
        assert_eq!(
            IconBadge::from_flags(false, false, false, true),
            IconBadge::Cli
        );
        assert_eq!(
            IconBadge::from_flags(false, false, false, false),
            IconBadge::None
        );
    }

    /// Whether an ARGB pixel is opaque and clearly red.
    fn is_red(p: &[u8; 4]) -> bool {
        p[0] == 255 && p[1] > 200 && p[2] < 90 && p[3] < 90
    }

    fn red_pixels(icon: &ksni::Icon) -> usize {
        icon.data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| is_red(p))
            .count()
    }

    /// The top-centre edge pixel: outside every glyph and the corner badge, so it is only red when the
    /// whole button background is red.
    fn top_centre(icon: &ksni::Icon) -> [u8; 4] {
        let off = ((icon.width / 2) * 4) as usize + (icon.width * 4) as usize;
        icon.data[off..off + 4].try_into().unwrap()
    }

    #[test]
    fn recording_and_paused_turn_the_whole_button_red() {
        for style in STYLES {
            let size = 32;
            let plain = render_icon(style, IconBadge::None, None, size);
            assert_eq!(red_pixels(&plain), 0, "{style:?} idle icon must not be red");
            for badge in [IconBadge::Recording, IconBadge::Paused] {
                let icon = render_icon(style, badge, None, size);
                assert!(
                    is_red(&top_centre(&icon)),
                    "{style:?} {badge:?} background should be red"
                );
                assert!(red_pixels(&icon) > (size * size) as usize / 8);
            }
        }
        // A custom image also gets the red background behind it.
        let mut img = RgbaImage::new(32, 32);
        for y in 20..28 {
            for x in 8..24 {
                img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
            }
        }
        let custom = render_icon(
            MenuBarIconStyle::Custom,
            IconBadge::Recording,
            Some(&img),
            32,
        );
        assert!(is_red(&top_centre(&custom)));
    }

    #[test]
    fn control_icons_are_distinct_and_stop_is_red() {
        for size in ICON_SIZES {
            let pause = render_control_icon(ControlGlyph::Pause, size);
            let resume = render_control_icon(ControlGlyph::Resume, size);
            let stop = render_control_icon(ControlGlyph::Stop, size);
            for icon in [&pause, &resume, &stop] {
                assert_eq!(icon.data.len(), (size * size * 4) as usize);
                assert!(visible_pixels(icon) > 10);
            }
            assert_ne!(pause.data, resume.data);
            assert_ne!(pause.data, stop.data);
            assert_eq!(red_pixels(&pause), 0);
            assert_eq!(red_pixels(&resume), 0);
            assert!(red_pixels(&stop) > (size * size) as usize / 4);
        }
    }

    /// Writes preview PNGs when `SNAPSHOTTY_TRAY_PREVIEW_DIR` is set (manual visual check only).
    #[test]
    fn dump_previews_when_requested() {
        let Ok(dir) = std::env::var("SNAPSHOTTY_TRAY_PREVIEW_DIR") else {
            return;
        };
        for style in STYLES {
            for badge in [IconBadge::None, IconBadge::Recording, IconBadge::Paused] {
                let icon = render_icon(style, badge, None, 48);
                let rgba: Vec<u8> = icon
                    .data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| [p[1], p[2], p[3], p[0]])
                    .collect();
                let img = RgbaImage::from_raw(48, 48, rgba).unwrap();
                img.save(format!("{dir}/{style:?}-{badge:?}.png")).unwrap();
            }
        }
        for glyph in [
            ControlGlyph::Pause,
            ControlGlyph::Resume,
            ControlGlyph::Stop,
        ] {
            let icon = render_control_icon(glyph, 48);
            let rgba: Vec<u8> = icon
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[1], p[2], p[3], p[0]])
                .collect();
            let img = RgbaImage::from_raw(48, 48, rgba).unwrap();
            img.save(format!("{dir}/control-{glyph:?}.png")).unwrap();
        }
    }

    #[test]
    fn custom_image_is_used_and_missing_custom_falls_back_to_default() {
        let mut img = RgbaImage::new(10, 10);
        for px in img.pixels_mut() {
            *px = image::Rgba([255, 0, 0, 255]);
        }
        let custom = render_icon(MenuBarIconStyle::Custom, IconBadge::None, Some(&img), 22);
        let fallback = render_icon(MenuBarIconStyle::Custom, IconBadge::None, None, 22);
        let default = render_icon(MenuBarIconStyle::Default, IconBadge::None, None, 22);
        assert_ne!(custom.data, fallback.data);
        assert_eq!(fallback.data, default.data);
        // Red custom pixel: ARGB bytes [255, 255, 0, 0] somewhere in the centre.
        assert!(custom.data.as_chunks::<4>().0.contains(&[255, 255, 0, 0]));
    }
}
