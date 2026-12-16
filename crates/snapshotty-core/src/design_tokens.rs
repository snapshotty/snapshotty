/// Semantic corner-radius ramp (~0.36 * height for controls, semantic constants for containers).
#[derive(Debug, Clone, Copy)]
pub struct Radius;

impl Radius {
    pub const CARD: f64 = 14.0;
    pub const WINDOW: f64 = 26.0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeFamily {
    Capsule,
    Circle,
    Squircle,
}

#[derive(Debug, Clone, Copy)]
pub struct ControlMetrics;

impl ControlMetrics {}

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

impl LiquidGlassTokens {}
