use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl Color {
    pub const TRANSPARENT: Self = Self::rgba(0.0, 0.0, 0.0, 0.0);
    pub const BLACK: Self = Self::rgb(0.0, 0.0, 0.0);
    pub const WHITE: Self = Self::rgb(1.0, 1.0, 1.0);

    pub const fn rgba(r: f64, g: f64, b: f64, a: f64) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: f64, g: f64, b: f64) -> Self {
        Self { r, g, b, a: 1.0 }
    }

    pub fn from_u8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: f64::from(r) / 255.0,
            g: f64::from(g) / 255.0,
            b: f64::from(b) / 255.0,
            a: f64::from(a) / 255.0,
        }
    }

    pub fn from_hex_u32(hex: u32) -> Self {
        Self::from_u8(
            ((hex >> 16) & 0xFF) as u8,
            ((hex >> 8) & 0xFF) as u8,
            (hex & 0xFF) as u8,
            255,
        )
    }

    pub fn from_hex_str(s: &str) -> Option<Self> {
        let raw = s.trim().trim_start_matches('#');
        match raw.len() {
            6 => {
                let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
                let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
                let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
                Some(Self::from_u8(r, g, b, 255))
            }
            8 => {
                let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
                let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
                let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
                let a = u8::from_str_radix(&raw[6..8], 16).ok()?;
                Some(Self::from_u8(r, g, b, a))
            }
            _ => None,
        }
    }

    pub fn to_u8(self) -> (u8, u8, u8, u8) {
        (
            (self.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.a.clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    pub fn with_alpha(self, alpha: f64) -> Self {
        Self {
            a: alpha.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Relative sRGB luminance according to WCAG 2.1.
    pub fn relative_luminance(self) -> f64 {
        fn lin(c: f64) -> f64 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    pub fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    pub fn to_hex(self) -> String {
        let (r, g, b, _) = self.to_u8();
        format!("#{r:02X}{g:02X}{b:02X}")
    }

    pub fn to_hex_alpha(self) -> String {
        let (r, g, b, a) = self.to_u8();
        if a == 255 {
            format!("#{r:02X}{g:02X}{b:02X}")
        } else {
            format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
        }
    }

    pub fn to_hsl(self) -> (f64, f64, f64) {
        let (r8, g8, b8, _) = self.to_u8();
        let r = f64::from(r8) / 255.0;
        let g = f64::from(g8) / 255.0;
        let b = f64::from(b8) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let l = (max + min) * 0.5;
        let d = max - min;
        if d < 1e-9 {
            return (0.0, 0.0, l * 100.0);
        }
        let s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        let mut h = if (max - r).abs() < 1e-9 {
            (g - b) / d + if g < b { 6.0 } else { 0.0 }
        } else if (max - g).abs() < 1e-9 {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
        h = (h * 60.0).rem_euclid(360.0);
        (h, s * 100.0, l * 100.0)
    }

    pub fn to_hsb(self) -> (f64, f64, f64) {
        let (r8, g8, b8, _) = self.to_u8();
        let r = f64::from(r8) / 255.0;
        let g = f64::from(g8) / 255.0;
        let b = f64::from(b8) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let s = if max < 1e-9 { 0.0 } else { d / max };
        let h = if d < 1e-9 {
            0.0
        } else if (max - r).abs() < 1e-9 {
            ((g - b) / d + if g < b { 6.0 } else { 0.0 }) * 60.0
        } else if (max - g).abs() < 1e-9 {
            ((b - r) / d + 2.0) * 60.0
        } else {
            ((r - g) / d + 4.0) * 60.0
        };
        (h.rem_euclid(360.0), s * 100.0, max * 100.0)
    }

    pub fn to_cmyk(self) -> (f64, f64, f64, f64) {
        let (r8, g8, b8, _) = self.to_u8();
        let r = f64::from(r8) / 255.0;
        let g = f64::from(g8) / 255.0;
        let b = f64::from(b8) / 255.0;
        let k = 1.0 - r.max(g).max(b);
        if k >= 1.0 - 1e-9 {
            return (0.0, 0.0, 0.0, 100.0);
        }
        let c = (1.0 - r - k) / (1.0 - k);
        let m = (1.0 - g - k) / (1.0 - k);
        let y = (1.0 - b - k) / (1.0 - k);
        (c * 100.0, m * 100.0, y * 100.0, k * 100.0)
    }

    /// Converts sRGB to CSS Color 4 OKLCH `(L 0..1, C, H degrees)`.
    pub fn to_oklch(self) -> (f64, f64, f64) {
        fn srgb_to_linear(c: f64) -> f64 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        let (r8, g8, b8, _) = self.to_u8();
        let r = srgb_to_linear(f64::from(r8) / 255.0);
        let g = srgb_to_linear(f64::from(g8) / 255.0);
        let b = srgb_to_linear(f64::from(b8) / 255.0);

        let l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
        let m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
        let s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;

        let l_ = l.cbrt();
        let m_ = m.cbrt();
        let s_ = s.cbrt();

        let ok_l = (0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_).clamp(0.0, 1.0);
        let ok_a = 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_;
        let ok_b = 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_;

        let mut c = (ok_a * ok_a + ok_b * ok_b).sqrt();
        let mut h = ok_b.atan2(ok_a).to_degrees().rem_euclid(360.0);
        if c < 1e-4 || ok_l <= 1e-5 || ok_l >= 1.0 - 1e-5 {
            c = 0.0;
            h = 0.0;
        }
        (ok_l, c, h)
    }

    pub fn format_as(self, format: ColorPickerFormat) -> String {
        let (r8, g8, b8, _) = self.to_u8();
        match format {
            ColorPickerFormat::Hex => self.to_hex(),
            ColorPickerFormat::Rgb => format!("rgb({r8}, {g8}, {b8})"),
            ColorPickerFormat::Hsl => {
                let (h, s, l) = self.to_hsl();
                let h_int = (h.round() as i64).rem_euclid(360);
                format!("hsl({}, {:.0}%, {:.0}%)", h_int, s.round(), l.round())
            }
            ColorPickerFormat::Hsb => {
                let (h, s, b) = self.to_hsb();
                let h_int = (h.round() as i64).rem_euclid(360);
                format!("hsb({}, {:.0}%, {:.0}%)", h_int, s.round(), b.round())
            }
            ColorPickerFormat::Cmyk => {
                let (c, m, y, k) = self.to_cmyk();
                format!(
                    "cmyk({:.0}%, {:.0}%, {:.0}%, {:.0}%)",
                    c.round(),
                    m.round(),
                    y.round(),
                    k.round()
                )
            }
            ColorPickerFormat::Oklch => {
                let (l, c, h) = self.to_oklch();
                format!("oklch({:.1}% {:.3} {:.1})", l * 100.0, c, h)
            }
            ColorPickerFormat::GtkRgba => {
                format!(
                    "rgba({:.3}, {:.3}, {:.3}, {:.2})",
                    self.r.clamp(0.0, 1.0),
                    self.g.clamp(0.0, 1.0),
                    self.b.clamp(0.0, 1.0),
                    self.a.clamp(0.0, 1.0)
                )
            }
        }
    }
}

/// All 7 color notation formats exposed in Pick Color and its result window (`Ctrl+1..7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ColorPickerFormat {
    #[default]
    Hex,
    Rgb,
    Hsl,
    Hsb,
    Cmyk,
    Oklch,
    GtkRgba,
}

impl ColorPickerFormat {
    pub const ALL: [Self; 7] = [
        Self::Hex,
        Self::Rgb,
        Self::Hsl,
        Self::Hsb,
        Self::Cmyk,
        Self::Oklch,
        Self::GtkRgba,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hex => "HEX",
            Self::Rgb => "RGB",
            Self::Hsl => "HSL",
            Self::Hsb => "HSB",
            Self::Cmyk => "CMYK",
            Self::Oklch => "OKLCH",
            Self::GtkRgba => "GTK RGBA",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hex" => Some(Self::Hex),
            "rgb" => Some(Self::Rgb),
            "hsl" => Some(Self::Hsl),
            "hsb" => Some(Self::Hsb),
            "cmyk" => Some(Self::Cmyk),
            "oklch" => Some(Self::Oklch),
            "gtk_rgba" | "gtkrgba" | "rgba" | "css" => Some(Self::GtkRgba),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_picker_formats_match_srgb_values() {
        let c = Color::from_u8(59, 130, 246, 255);
        assert_eq!(c.format_as(ColorPickerFormat::Hex), "#3B82F6");
        assert_eq!(c.format_as(ColorPickerFormat::Rgb), "rgb(59, 130, 246)");
        assert!(c.format_as(ColorPickerFormat::Hsl).starts_with("hsl("));
        assert!(c.format_as(ColorPickerFormat::Hsb).starts_with("hsb("));
        assert!(c.format_as(ColorPickerFormat::Cmyk).starts_with("cmyk("));
        assert!(c.format_as(ColorPickerFormat::Oklch).starts_with("oklch("));
        assert!(c.format_as(ColorPickerFormat::GtkRgba).starts_with("rgba("));
    }
}
