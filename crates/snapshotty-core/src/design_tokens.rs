use crate::Color;

/// Semantic corner-radius ramp (~0.36 * height for controls, semantic constants for containers).
#[derive(Debug, Clone, Copy)]
pub struct Radius;

impl Radius {
    pub const CONTROL_XS: f64 = 6.0;
    pub const CONTROL_S: f64 = 8.0;
    pub const CONTROL_M: f64 = 10.0;
    pub const CONTROL_L: f64 = 12.0;
    pub const CONTROL_XL: f64 = 14.0;

    pub const ORNAMENT: f64 = 4.0;
    pub const TILE: f64 = 8.0;
    pub const CARD: f64 = 14.0;
    pub const PANEL: f64 = 20.0;
    pub const WINDOW: f64 = 26.0;

    pub fn control_for_height(height: f64) -> f64 {
        let target = height * 0.36;
        let ramp = [
            Self::CONTROL_XS,
            Self::CONTROL_S,
            Self::CONTROL_M,
            Self::CONTROL_L,
            Self::CONTROL_XL,
        ];
        let mut best = ramp[0];
        let mut best_dist = (target - best).abs();
        for r in &ramp[1..] {
            let d = (target - *r).abs();
            // Ties resolve downward by strict `<`.
            if d < best_dist {
                best = *r;
                best_dist = d;
            }
        }
        best
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeFamily {
    Capsule,
    Circle,
    Squircle,
}

#[derive(Debug, Clone, Copy)]
pub struct ControlMetrics;

impl ControlMetrics {
    pub const TOOLBAR_BUTTON: f64 = 28.0;
    pub const BOTTOM_BAR_CONTROL: f64 = 28.0;
    pub const RECORDING_TOOLBAR_BUTTON: f64 = 32.0;
    pub const QUICK_PROPERTY_CHIP: f64 = 24.0;
    pub const KEYCAP: f64 = 18.0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquidGlassEmphasis {
    Primary,
    Secondary,
    Destructive,
    ContextPill,
    Overlay,
}

/// 4-layer optical composite tokens (Substrate, Refraction Sheen, Body Wash, Specular Hairline).
#[derive(Debug, Clone, Copy)]
pub struct LiquidGlassTokens;

impl LiquidGlassTokens {
    pub const BASE_DARKNESS: f64 = 0.28;
    pub const LIGHT_SUBSTRATE_MULTIPLIER: f64 = 0.55;
    pub const HAIRLINE_WIDTH: f64 = 0.5;
    pub const RIM_WIDTH: f64 = 0.75;

    pub fn substrate_fill(dark_mode: bool, opacity: f64) -> Color {
        if dark_mode {
            Color::rgba(0.0, 0.0, 0.0, opacity)
        } else {
            Color::rgba(1.0, 1.0, 1.0, opacity * Self::LIGHT_SUBSTRATE_MULTIPLIER)
        }
    }

    pub fn hairline_gradient(hovered: bool) -> (Color, Color) {
        if hovered {
            (
                Color::rgba(1.0, 1.0, 1.0, 0.24),
                Color::rgba(1.0, 1.0, 1.0, 0.08),
            )
        } else {
            (
                Color::rgba(1.0, 1.0, 1.0, 0.16),
                Color::rgba(1.0, 1.0, 1.0, 0.04),
            )
        }
    }

    pub fn rim_leading_opacity(hovered: bool) -> f64 {
        if hovered { 0.56 } else { 0.34 }
    }

    pub fn rim_trailing_opacity(hovered: bool) -> f64 {
        if hovered { 0.42 } else { 0.22 }
    }

    pub fn substrate_opacity(emphasis: LiquidGlassEmphasis, hovered: bool, pressed: bool) -> f64 {
        match emphasis {
            LiquidGlassEmphasis::Primary => {
                if pressed {
                    0.38
                } else if hovered {
                    0.28
                } else {
                    0.20
                }
            }
            LiquidGlassEmphasis::Secondary => {
                if pressed {
                    0.30
                } else if hovered {
                    0.22
                } else {
                    0.12
                }
            }
            LiquidGlassEmphasis::Destructive => {
                if pressed {
                    0.30
                } else if hovered {
                    0.20
                } else {
                    0.10
                }
            }
            LiquidGlassEmphasis::ContextPill => {
                if pressed {
                    0.36
                } else if hovered {
                    0.28
                } else {
                    0.20
                }
            }
            LiquidGlassEmphasis::Overlay => {
                if pressed {
                    0.52
                } else if hovered {
                    0.44
                } else {
                    0.34
                }
            }
        }
    }

    /// Resolves legible foreground ink against an optional surface tint (Rule 3).
    pub fn ink_on_tint(tint: Option<Color>, dark_mode: bool) -> Color {
        match tint {
            Some(c) => {
                if c.relative_luminance() > 0.42 {
                    Color::from_hex_u32(0x18181B)
                } else {
                    Color::WHITE
                }
            }
            None => {
                if dark_mode {
                    Color::rgba(1.0, 1.0, 1.0, 0.94)
                } else {
                    Color::rgba(0.09, 0.09, 0.11, 0.92)
                }
            }
        }
    }
}
