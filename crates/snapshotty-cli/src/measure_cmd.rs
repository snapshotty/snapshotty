use image::ImageReader;
use serde::{Serialize, Serializer};
use snapshotty_measure::{
    MeasureAxis, MeasureEdgeScanner, MeasurePixel, MeasurePixelRect, MeasureRaster,
};
use snapshotty_proto::{
    CaptureAreaParams, CaptureOptions, CaptureScreenParams, CaptureWindowParams, CliCaptureResult,
    CliError, CliErrorCode, CliImageFormat, CliRect, CliWindow, DisplaySelector, WindowSelector,
};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::client::CliSocketClient;
use crate::output::{
    HumanReadable, OutputDestination, OutputRenderer, expand_tilde, format_rect,
    move_staged_to_output, normalize_lexical_path, preflight_output, write_stdout_str,
};

pub const DEFAULT_MAX_PIXELS: u64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasurePoint {
    pub x: f64,
    pub y: f64,
}

impl MeasurePoint {
    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split(',').collect();
        if parts.len() != 2 {
            return Err(format!("expected x,y, got '{s}'"));
        }
        let x = parts[0]
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("invalid x coordinate in '{s}'"))?;
        let y = parts[1]
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("invalid y coordinate in '{s}'"))?;
        if !x.is_finite() || !y.is_finite() {
            return Err(format!("coordinates must be finite in '{s}'"));
        }
        Ok(Self { x, y })
    }
}

impl std::fmt::Display for MeasurePoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{},{}",
            format_measure_number(self.x),
            format_measure_number(self.y)
        )
    }
}

impl Serialize for MeasurePoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Helper {
            #[serde(serialize_with = "serialize_clean_f64")]
            x: f64,
            #[serde(serialize_with = "serialize_clean_f64")]
            y: f64,
        }
        Helper {
            x: self.x,
            y: self.y,
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CleanRect(pub CliRect);

impl Serialize for CleanRect {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Helper {
            #[serde(serialize_with = "serialize_clean_f64")]
            height: f64,
            #[serde(serialize_with = "serialize_clean_f64")]
            width: f64,
            #[serde(serialize_with = "serialize_clean_f64")]
            x: f64,
            #[serde(serialize_with = "serialize_clean_f64")]
            y: f64,
        }
        Helper {
            height: self.0.height,
            width: self.0.width,
            x: self.0.x,
            y: self.0.y,
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CliMeasureSourceKind {
    Image,
    Screen,
    Window,
    Area,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliMeasureSource {
    pub kind: CliMeasureSourceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub width: i32,
    pub height: i32,
    #[serde(serialize_with = "serialize_clean_f64")]
    pub scale: f64,
    #[serde(
        rename = "displayID",
        alias = "displayId",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<CliWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CliMeasureExtent {
    #[serde(serialize_with = "serialize_clean_opt_f64")]
    pub width: Option<f64>,
    #[serde(serialize_with = "serialize_clean_opt_f64")]
    pub height: Option<f64>,
    pub rect: CleanRect,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CliMeasurement {
    Span {
        at: MeasurePoint,
        axis: MeasureAxis,
        points: CliMeasureExtent,
        pixels: CliMeasureExtent,
    },
    Box {
        input: CleanRect,
        snapped: bool,
        points: CliMeasureExtent,
        pixels: CliMeasureExtent,
    },
}

impl CliMeasurement {
    pub fn points(&self) -> &CliMeasureExtent {
        match self {
            Self::Span { points, .. } | Self::Box { points, .. } => points,
        }
    }

    pub fn pixels(&self) -> &CliMeasureExtent {
        match self {
            Self::Span { pixels, .. } | Self::Box { pixels, .. } => pixels,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CliMeasureResult {
    pub measurements: Vec<CliMeasurement>,
    pub source: CliMeasureSource,
    pub tolerance: i32,
}

impl HumanReadable for CliMeasureResult {
    fn human_description(&self) -> String {
        if self.measurements.is_empty() {
            return "No measurements.".to_string();
        }
        self.measurements
            .iter()
            .map(|m| {
                let label = match m {
                    CliMeasurement::Span { at, .. } => format!("span @{at}"),
                    CliMeasurement::Box { input, points, .. } => {
                        format!(
                            "box {} → {}",
                            format_rect(&input.0),
                            format_rect(&points.rect.0)
                        )
                    }
                };
                format!(
                    "{label}  {} pt  ({} px)",
                    format_extent_size(m.points()),
                    format_extent_size(m.pixels())
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn format_extent_size(extent: &CliMeasureExtent) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(w) = extent.width {
        parts.push(format_measure_number(w));
    }
    if let Some(h) = extent.height {
        parts.push(format_measure_number(h));
    }
    parts.join(" × ")
}

#[derive(Debug, Clone, PartialEq)]
pub struct MeasureRequest {
    pub points: Vec<MeasurePoint>,
    pub boxes: Vec<CliRect>,
    pub axis: MeasureAxis,
    pub tolerance: i32,
    pub snap: bool,
    pub inputs_are_pixels: bool,
}

impl Default for MeasureRequest {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            boxes: Vec::new(),
            axis: MeasureAxis::Both,
            tolerance: MeasureEdgeScanner::DEFAULT_TOLERANCE,
            snap: true,
            inputs_are_pixels: false,
        }
    }
}

pub fn measure_raster(
    raster: &MeasureRaster,
    scale: f64,
    request: &MeasureRequest,
) -> Result<Vec<CliMeasurement>, CliError> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(CliError::new(
            CliErrorCode::InvalidArguments,
            format!("Scale must be greater than 0, got {scale}"),
        ));
    }

    let geometry = MeasureGeometry {
        width: raster.width,
        height: raster.height,
        scale,
        inputs_are_pixels: request.inputs_are_pixels,
    };

    let mut measurements = Vec::with_capacity(request.points.len() + request.boxes.len());

    // Spans first (in --at order)
    for &point in &request.points {
        let pixel = geometry.pixel_for(point)?;
        let span = MeasureEdgeScanner::span(raster, pixel, request.axis, request.tolerance);
        let rect = MeasurePixelRect::new(span.left, span.top, span.right, span.bottom);
        measurements.push(CliMeasurement::Span {
            at: point,
            axis: request.axis,
            points: geometry.extent(rect, span.width(), span.height(), true),
            pixels: geometry.extent(rect, span.width(), span.height(), false),
        });
    }

    // Then boxes (in --box order)
    for &box_rect in &request.boxes {
        let input = geometry.pixel_rect_for(box_rect)?;
        let rect = if request.snap {
            MeasureEdgeScanner::snap(input, raster, request.tolerance)
        } else {
            input
        };
        measurements.push(CliMeasurement::Box {
            input: CleanRect(box_rect),
            snapped: request.snap,
            points: geometry.extent(rect, Some(rect.width()), Some(rect.height()), true),
            pixels: geometry.extent(rect, Some(rect.width()), Some(rect.height()), false),
        });
    }

    Ok(measurements)
}

struct MeasureGeometry {
    width: i32,
    height: i32,
    scale: f64,
    inputs_are_pixels: bool,
}

impl MeasureGeometry {
    fn input_scale(&self) -> f64 {
        if self.inputs_are_pixels {
            1.0
        } else {
            self.scale
        }
    }

    fn pixel_for(&self, point: MeasurePoint) -> Result<MeasurePixel, CliError> {
        let s = self.input_scale();
        let x = (point.x * s).floor();
        let y = (point.y * s).floor();
        if x < 0.0 || y < 0.0 || x >= f64::from(self.width) || y >= f64::from(self.height) {
            return Err(self.out_of_bounds(&format!("Point {point} is outside the image")));
        }
        Ok(MeasurePixel::new(x as i32, y as i32))
    }

    fn pixel_rect_for(&self, rect: CliRect) -> Result<MeasurePixelRect, CliError> {
        let s = self.input_scale();
        let min_x = (rect.x * s).floor();
        let min_y = (rect.y * s).floor();
        let max_x = ((rect.x + rect.width) * s).ceil() - 1.0;
        let max_y = ((rect.y + rect.height) * s).ceil() - 1.0;
        if max_x < 0.0
            || max_y < 0.0
            || min_x >= f64::from(self.width)
            || min_y >= f64::from(self.height)
        {
            return Err(
                self.out_of_bounds(&format!("Box {} is outside the image", format_rect(&rect)))
            );
        }
        let clamped_min_x = min_x.max(0.0) as i32;
        let clamped_min_y = min_y.max(0.0) as i32;
        let clamped_max_x = max_x.max(min_x).min(f64::from(self.width - 1)) as i32;
        let clamped_max_y = max_y.max(min_y).min(f64::from(self.height - 1)) as i32;
        Ok(MeasurePixelRect::new(
            clamped_min_x,
            clamped_min_y,
            clamped_max_x,
            clamped_max_y,
        ))
    }

    fn extent(
        &self,
        rect: MeasurePixelRect,
        width: Option<i32>,
        height: Option<i32>,
        in_points: bool,
    ) -> CliMeasureExtent {
        let factor = if in_points { 1.0 / self.scale } else { 1.0 };
        let convert = |px: i32| round_three_decimals(f64::from(px) * factor);
        CliMeasureExtent {
            width: width.map(convert),
            height: height.map(convert),
            rect: CleanRect(CliRect::new(
                convert(rect.min_x),
                convert(rect.min_y),
                convert(rect.width()),
                convert(rect.height()),
            )),
        }
    }

    fn out_of_bounds(&self, message: &str) -> CliError {
        let pt_w = format_measure_number(f64::from(self.width) / self.scale);
        let pt_h = format_measure_number(f64::from(self.height) / self.scale);
        let unit = if self.inputs_are_pixels {
            "pixels"
        } else {
            "points"
        };
        CliError::new(CliErrorCode::InvalidArguments, message).with_hint(format!(
            "The image is {pt_w} × {pt_h} pt ({} × {} px, scale {}); coordinates are {unit} from its top-left corner",
            self.width,
            self.height,
            format_measure_number(self.scale)
        ))
    }
}

pub fn round_three_decimals(value: f64) -> f64 {
    let r = (value * 1000.0).round() / 1000.0;
    if r == 0.0 { 0.0 } else { r }
}

pub fn format_measure_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let rounded = round_three_decimals(value);
    if rounded.fract() == 0.0 && rounded.abs() < 1e15 {
        return format!("{}", rounded as i64);
    }
    let formatted = format!("{rounded:.3}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

pub fn resolve_image_path(raw: &str, current_dir: &Path) -> PathBuf {
    let expanded = expand_tilde(raw);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        current_dir.join(expanded)
    };
    normalize_lexical_path(&joined)
}

#[derive(Debug)]
pub struct LoadedMeasureImage {
    pub raster: MeasureRaster,
    pub scale: f64,
}

pub fn load_measure_image(path: &Path, max_pixels: u64) -> Result<LoadedMeasureImage, CliError> {
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            return Err(CliError::new(
                CliErrorCode::TargetNotFound,
                format!("No image at {}", path.display()),
            )
            .with_hint("Relative paths start at the current directory"));
        }
    };
    if metadata.is_dir() {
        return Err(CliError::new(
            CliErrorCode::TargetNotFound,
            format!("No image at {}", path.display()),
        )
        .with_hint("Relative paths start at the current directory"));
    }

    let reader = ImageReader::open(path)
        .map_err(|_| unreadable_image_error(path))?
        .with_guessed_format()
        .map_err(|_| unreadable_image_error(path))?;

    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| unreadable_image_error(path))?;
    check_pixel_limit(w, h, max_pixels)?;

    // Re-open to decode full image
    let decoded = ImageReader::open(path)
        .map_err(|_| unreadable_image_error(path))?
        .with_guessed_format()
        .map_err(|_| unreadable_image_error(path))?
        .decode()
        .map_err(|_| unreadable_image_error(path))?;

    check_pixel_limit(decoded.width(), decoded.height(), max_pixels)?;

    let raster = MeasureRaster::from_dynamic_image(&decoded).map_err(|e| {
        CliError::new(
            CliErrorCode::Internal,
            format!("Could not read the pixels of {}: {e}", path.display()),
        )
    })?;

    let scale = detect_image_scale(path).unwrap_or(1.0);
    Ok(LoadedMeasureImage { raster, scale })
}

pub fn detect_image_scale(path: &Path) -> Option<f64> {
    detect_png_scale(path).or_else(|| detect_jpeg_scale(path))
}

/// Reads JPEG JFIF (`APP0`) or EXIF (`APP1`) DPI metadata and returns scale (`dpi / 72`)
/// rounded to nearest quarter in `1.0..=8.0`.
pub fn detect_jpeg_scale(path: &Path) -> Option<f64> {
    let data = fs::read(path).ok()?;
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    let mut jfif_dpi: Option<f64> = None;
    while i + 3 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let payload = &data[i + 2..i + seg_len];
        if marker == 0xE0 && payload.len() >= 14 && &payload[..5] == b"JFIF\0" {
            let units = payload[7];
            let x_density = u16::from_be_bytes([payload[8], payload[9]]);
            let y_density = u16::from_be_bytes([payload[10], payload[11]]);
            let density = f64::from(x_density.max(y_density));
            if density > 0.0 {
                let dpi = match units {
                    1 => Some(density),
                    2 => Some(density * 2.54),
                    _ => None,
                };
                if let Some(d) = dpi {
                    jfif_dpi = Some(d);
                }
            }
        } else if marker == 0xE1
            && payload.len() >= 14
            && &payload[..6] == b"Exif\0\0"
            && let Some(dpi) = parse_exif_dpi(&payload[6..])
        {
            let scale = ((dpi / 72.0) * 4.0).round() / 4.0;
            if (1.0..=8.0).contains(&scale) {
                return Some(scale);
            }
        }
        i += seg_len;
    }
    if let Some(dpi) = jfif_dpi {
        let scale = ((dpi / 72.0) * 4.0).round() / 4.0;
        if (1.0..=8.0).contains(&scale) {
            return Some(scale);
        }
    }
    None
}

fn parse_exif_dpi(tiff: &[u8]) -> Option<f64> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let b = tiff.get(off..off + 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let b = tiff.get(off..off + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd0 = u32_at(4)? as usize;
    let count = u16_at(ifd0)? as usize;
    let mut x_res: Option<f64> = None;
    let mut y_res: Option<f64> = None;
    let mut unit: u16 = 2; // inches by TIFF spec default
    for idx in 0..count {
        let entry = ifd0 + 2 + idx * 12;
        let tag = u16_at(entry)?;
        let ty = u16_at(entry + 2)?;
        let val_cnt = u32_at(entry + 4)?;
        if tag == 0x011A || tag == 0x011B {
            if ty == 5 && val_cnt >= 1 {
                let off = u32_at(entry + 8)? as usize;
                let num = f64::from(u32_at(off)?);
                let den = f64::from(u32_at(off + 4)?);
                if den > 0.0 && num > 0.0 {
                    let v = num / den;
                    if tag == 0x011A {
                        x_res = Some(v);
                    } else {
                        y_res = Some(v);
                    }
                }
            }
        } else if tag == 0x0128 {
            unit = u16_at(entry + 8).unwrap_or(2);
        }
    }
    let res = x_res.or(y_res)?;
    match unit {
        2 => Some(res),
        3 => Some(res * 2.54),
        _ => None,
    }
}

fn unreadable_image_error(path: &Path) -> CliError {
    CliError::new(
        CliErrorCode::InvalidArguments,
        format!("{} is not an image Snapshotty can read", path.display()),
    )
    .with_hint("Pass a PNG, JPEG, WebP, GIF, BMP, or TIFF image")
}

fn check_pixel_limit(width: u32, height: u32, max_pixels: u64) -> Result<(), CliError> {
    let total = u64::from(width).saturating_mul(u64::from(height));
    if total > max_pixels {
        let mp = format_measure_number(max_pixels as f64 / 1_000_000.0);
        return Err(CliError::new(
            CliErrorCode::InvalidArguments,
            format!("The image is {width}×{height} pixels, over the {mp} megapixel limit"),
        )
        .with_hint("Crop or downscale it first"));
    }
    Ok(())
}

/// Reads PNG `pHYs` chunk if present and converts pixels-per-meter to DPI ÷ 72,
/// rounded to the nearest quarter (1..=8), else returns `None`.
pub fn detect_png_scale(path: &Path) -> Option<f64> {
    let mut file = File::open(path).ok()?;
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig).ok()?;
    if sig != [137, 80, 78, 71, 13, 10, 26, 10] {
        return None;
    }

    loop {
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() {
            return None;
        }
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let chunk_type = [header[4], header[5], header[6], header[7]];

        if &chunk_type == b"pHYs" && len == 9 {
            let mut data = [0u8; 9];
            file.read_exact(&mut data).ok()?;
            let ppu_x = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let ppu_y = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            let unit = data[8];
            if unit == 1 {
                let ppu = if ppu_x > 0 { ppu_x } else { ppu_y };
                if ppu > 0 {
                    let dpi = f64::from(ppu) * 0.0254;
                    let scale = ((dpi / 72.0) * 4.0).round() / 4.0;
                    if (1.0..=8.0).contains(&scale) {
                        return Some(scale);
                    }
                }
            }
            return None;
        }

        if &chunk_type == b"IDAT" || &chunk_type == b"IEND" {
            return None;
        }

        // Skip chunk payload + 4-byte CRC
        let skip = u64::from(len) + 4;
        if std::io::copy(&mut file.by_ref().take(skip), &mut std::io::sink()).ok()? != skip {
            return None;
        }
    }
}

pub fn measure_image(
    raw_path: &str,
    current_dir: &Path,
    request: &MeasureRequest,
    scale_override: Option<f64>,
) -> Result<CliMeasureResult, CliError> {
    let resolved = resolve_image_path(raw_path, current_dir);
    let loaded = load_measure_image(&resolved, DEFAULT_MAX_PIXELS)?;
    let scale = scale_override.unwrap_or(loaded.scale);
    let measurements = measure_raster(&loaded.raster, scale, request)?;
    Ok(CliMeasureResult {
        measurements,
        source: CliMeasureSource {
            kind: CliMeasureSourceKind::Image,
            path: Some(resolved.to_string_lossy().into_owned()),
            width: loaded.raster.width,
            height: loaded.raster.height,
            scale,
            display_id: None,
            window: None,
        },
        tolerance: request.tolerance,
    })
}

pub fn fixed_measure_capture_options() -> CaptureOptions {
    CaptureOptions {
        format: CliImageFormat::Png,
        quality: None,
        max_dimension: None,
        show_cursor: false,
        window_shadow: false,
    }
}

pub fn run_measure_capture<F>(
    kind: CliMeasureSourceKind,
    request: &MeasureRequest,
    keep: Option<&OutputDestination>,
    force: bool,
    capture_fn: F,
) -> Result<CliMeasureResult, CliError>
where
    F: FnOnce() -> Result<CliCaptureResult, CliError>,
{
    let mut result = capture_fn()?;
    let staged_paths: Vec<String> = result.files.iter().map(|f| f.path.clone()).collect();
    if result.files.len() != 1 {
        for path in &staged_paths {
            let _ = fs::remove_file(path);
        }
        return Err(CliError::new(
            CliErrorCode::Internal,
            format!(
                "Expected one capture to measure, got {}",
                result.files.len()
            ),
        ));
    }

    let mut kept_path: Option<String> = None;
    if let Some(dest) = keep {
        // Keep before measuring so the image survives even when a point is out of bounds.
        result = move_staged_to_output(result, dest, force, |_| {
            Err(CliError::new(
                CliErrorCode::InvalidArguments,
                "--keep cannot write to stdout",
            ))
        })?;
        kept_path = Some(result.files[0].path.clone());
    }

    struct StagedCleanup(Option<String>);
    impl Drop for StagedCleanup {
        fn drop(&mut self) {
            if let Some(path) = &self.0 {
                let _ = fs::remove_file(path);
            }
        }
    }
    let _cleanup = StagedCleanup(if kept_path.is_none() {
        Some(staged_paths[0].clone())
    } else {
        None
    });

    let file = &result.files[0];
    let loaded = load_measure_image(Path::new(&file.path), DEFAULT_MAX_PIXELS).map_err(|e| {
        CliError::new(
            CliErrorCode::Internal,
            format!("Could not read the capture at {}: {}", file.path, e.message),
        )
    })?;
    let measurements = measure_raster(&loaded.raster, file.scale, request)?;
    Ok(CliMeasureResult {
        measurements,
        source: CliMeasureSource {
            kind,
            path: kept_path,
            width: loaded.raster.width,
            height: loaded.raster.height,
            scale: file.scale,
            display_id: file.display_id,
            window: file.window.clone(),
        },
        tolerance: request.tolerance,
    })
}

pub fn execute_measure_image(
    path: &str,
    request: &MeasureRequest,
    scale: Option<f64>,
    renderer: &OutputRenderer,
) -> Result<(), CliError> {
    let cwd = std::env::current_dir().map_err(|e| {
        CliError::new(
            CliErrorCode::Internal,
            format!("Could not determine current directory: {e}"),
        )
    })?;
    let result = measure_image(path, &cwd, request, scale)?;
    let rendered = renderer.render(&result)?;
    write_stdout_str(&rendered);
    Ok(())
}

pub enum MeasureCaptureTarget {
    Screen(DisplaySelector),
    Window(WindowSelector),
    Area(CliRect),
}

pub fn execute_measure_capture(
    target: MeasureCaptureTarget,
    request: &MeasureRequest,
    keep_arg: Option<&str>,
    force: bool,
    client_fn: impl FnOnce() -> Result<CliSocketClient, CliError>,
    renderer: &OutputRenderer,
) -> Result<(), CliError> {
    let cwd = std::env::current_dir().map_err(|e| {
        CliError::new(
            CliErrorCode::Internal,
            format!("Could not determine current directory: {e}"),
        )
    })?;
    let keep_dest = keep_arg.map(|arg| OutputDestination::resolve(Some(arg), &cwd));
    if let Some(dest) = &keep_dest {
        preflight_output(dest, force)?;
    }

    let mut client = client_fn()?;
    let options = fixed_measure_capture_options();

    let (kind, capture_res) = match target {
        MeasureCaptureTarget::Screen(display) => (
            CliMeasureSourceKind::Screen,
            client.call::<_, CliCaptureResult>(
                "capture.screen",
                &CaptureScreenParams { display, options },
            ),
        ),
        MeasureCaptureTarget::Window(window) => (
            CliMeasureSourceKind::Window,
            client.call::<_, CliCaptureResult>(
                "capture.window",
                &CaptureWindowParams { window, options },
            ),
        ),
        MeasureCaptureTarget::Area(rect) => (
            CliMeasureSourceKind::Area,
            client
                .call::<_, CliCaptureResult>("capture.area", &CaptureAreaParams { rect, options }),
        ),
    };

    let result = run_measure_capture(kind, request, keep_dest.as_ref(), force, || capture_res)?;
    let rendered = renderer.render(&result)?;
    write_stdout_str(&rendered);
    Ok(())
}

fn serialize_clean_f64<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    let v = if *value == 0.0 { 0.0 } else { *value };
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        serializer.serialize_i64(v as i64)
    } else {
        serializer.serialize_f64(v)
    }
}

fn serialize_clean_opt_f64<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => serialize_clean_f64(v, serializer),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage};
    use snapshotty_proto::CliCapturedFile;
    use tempfile::TempDir;

    /// 200x100 white PNG with a blue card at x 40..=119, y 20..=59 (80x40 px).
    fn write_synthetic_png(path: &Path, ppu_meters: Option<u32>) {
        let mut img = RgbaImage::from_pixel(200, 100, Rgba([255, 255, 255, 255]));
        for y in 20..=59 {
            for x in 40..=119 {
                img.put_pixel(x, y, Rgba([0, 102, 255, 255]));
            }
        }
        let mut raw_png = Vec::new();
        {
            let encoder = image::codecs::png::PngEncoder::new(&mut raw_png);
            encoder
                .write_image(img.as_raw(), 200, 100, image::ExtendedColorType::Rgba8)
                .unwrap();
        }
        if let Some(ppu) = ppu_meters {
            // Insert pHYs chunk right after IHDR (8-byte sig + 4-byte len + 4-byte IHDR + 13-byte data + 4-byte crc = 33 bytes)
            let mut phys_data = Vec::with_capacity(9);
            phys_data.extend_from_slice(&ppu.to_be_bytes());
            phys_data.extend_from_slice(&ppu.to_be_bytes());
            phys_data.push(1); // unit: meters

            let mut chunk = Vec::with_capacity(21);
            chunk.extend_from_slice(&9u32.to_be_bytes());
            chunk.extend_from_slice(b"pHYs");
            chunk.extend_from_slice(&phys_data);
            let crc = crc32(b"pHYs", &phys_data);
            chunk.extend_from_slice(&crc.to_be_bytes());

            let mut with_phys = Vec::with_capacity(raw_png.len() + chunk.len());
            with_phys.extend_from_slice(&raw_png[..33]);
            with_phys.extend_from_slice(&chunk);
            with_phys.extend_from_slice(&raw_png[33..]);
            fs::write(path, with_phys).unwrap();
        } else {
            fs::write(path, raw_png).unwrap();
        }
    }

    fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc: u32 = 0xffff_ffff;
        for &b in chunk_type.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xedb8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn measure_image_local_png_with_phys_dpi_and_json_schema() {
        let tmp = TempDir::new().unwrap();
        let img_path = tmp.path().join("card@2x.png");
        // 5669 px/m * 0.0254 = 143.9926 DPI -> scale 2.0
        write_synthetic_png(&img_path, Some(5669));

        let req = MeasureRequest {
            points: vec![MeasurePoint { x: 25.0, y: 15.0 }],
            boxes: vec![CliRect::new(0.0, 0.0, 100.0, 50.0)],
            axis: MeasureAxis::Both,
            tolerance: 3,
            snap: true,
            inputs_are_pixels: false,
        };

        let result = measure_image("card@2x.png", tmp.path(), &req, None).unwrap();
        assert_eq!(result.source.kind, CliMeasureSourceKind::Image);
        assert_eq!(result.source.width, 200);
        assert_eq!(result.source.height, 100);
        assert_eq!(result.source.scale, 2.0);
        assert_eq!(result.tolerance, 3);
        assert_eq!(result.measurements.len(), 2);

        // First measurement is span, second is box
        match &result.measurements[0] {
            CliMeasurement::Span { points, pixels, .. } => {
                assert_eq!(points.width, Some(40.0));
                assert_eq!(points.height, Some(20.0));
                assert_eq!(pixels.width, Some(80.0));
                assert_eq!(pixels.height, Some(40.0));
            }
            other => panic!("expected span, got {other:?}"),
        }
        match &result.measurements[1] {
            CliMeasurement::Box {
                points,
                pixels,
                snapped,
                ..
            } => {
                assert!(*snapped);
                assert_eq!(points.rect.0, CliRect::new(20.0, 10.0, 40.0, 20.0));
                assert_eq!(pixels.rect.0, CliRect::new(40.0, 20.0, 80.0, 40.0));
            }
            other => panic!("expected box, got {other:?}"),
        }

        // Verify exact JSON schema keys & formatting
        let json_str = OutputRenderer::json(&result, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["tolerance"], 3);
        assert_eq!(parsed["source"]["scale"], 2);
        assert_eq!(parsed["source"]["width"], 200);
        assert_eq!(parsed["source"]["height"], 100);
        assert_eq!(parsed["source"]["kind"], "image");
        assert_eq!(parsed["measurements"][0]["kind"], "span");
        assert_eq!(parsed["measurements"][1]["kind"], "box");
    }

    #[test]
    fn measure_image_single_axis_emits_explicit_null_and_scale_override() {
        let tmp = TempDir::new().unwrap();
        let img_path = tmp.path().join("shot.png");
        write_synthetic_png(&img_path, Some(5669));

        let req = MeasureRequest {
            points: vec![MeasurePoint { x: 50.0, y: 30.0 }],
            boxes: vec![],
            axis: MeasureAxis::Horizontal,
            tolerance: 3,
            snap: true,
            inputs_are_pixels: false,
        };
        let result =
            measure_image(&img_path.to_string_lossy(), Path::new("/"), &req, Some(1.0)).unwrap();
        assert_eq!(result.source.scale, 1.0);
        let json_str = OutputRenderer::json(&result, false).unwrap();
        assert!(json_str.contains(r#""height":null"#), "got {json_str}");
        assert!(json_str.contains(r#""width":80"#), "got {json_str}");

        // --pixels at scale 2
        let px_req = MeasureRequest {
            points: vec![MeasurePoint { x: 50.0, y: 30.0 }],
            boxes: vec![],
            axis: MeasureAxis::Both,
            tolerance: 3,
            snap: true,
            inputs_are_pixels: true,
        };
        let px_res =
            measure_image(&img_path.to_string_lossy(), Path::new("/"), &px_req, None).unwrap();
        assert_eq!(px_res.measurements[0].points().width, Some(40.0));
        assert_eq!(px_res.measurements[0].pixels().width, Some(80.0));
    }

    #[test]
    fn measure_image_errors_and_100mp_guard() {
        let tmp = TempDir::new().unwrap();
        let bad_file = tmp.path().join("notes.png");
        fs::write(&bad_file, b"not an image").unwrap();
        let good_file = tmp.path().join("small.png");
        write_synthetic_png(&good_file, None);

        let req = MeasureRequest {
            points: vec![MeasurePoint { x: 10.0, y: 10.0 }],
            ..Default::default()
        };

        let missing_err = measure_image("missing.png", tmp.path(), &req, None).unwrap_err();
        assert_eq!(missing_err.code, CliErrorCode::TargetNotFound);
        assert_eq!(missing_err.code.exit_code(), 4);

        let bad_err = measure_image("notes.png", tmp.path(), &req, None).unwrap_err();
        assert_eq!(bad_err.code, CliErrorCode::InvalidArguments);
        assert_eq!(bad_err.code.exit_code(), 2);

        let limit_err = load_measure_image(&good_file, 10_000).unwrap_err();
        assert_eq!(limit_err.code, CliErrorCode::InvalidArguments);
        assert!(limit_err.message.contains("200×100 pixels"));

        // Out of bounds point
        let oob_req = MeasureRequest {
            points: vec![MeasurePoint { x: 200.0, y: 10.0 }],
            ..Default::default()
        };
        let oob_err = measure_image("small.png", tmp.path(), &oob_req, None).unwrap_err();
        assert_eq!(oob_err.code, CliErrorCode::InvalidArguments);
        assert!(oob_err.hint.unwrap().contains("200 × 100 pt"));
    }

    #[test]
    fn measure_capture_deletes_staged_unless_kept() {
        let tmp = TempDir::new().unwrap();
        let staged = tmp.path().join("staged.png");
        write_synthetic_png(&staged, None);

        let req = MeasureRequest {
            points: vec![MeasurePoint { x: 25.0, y: 15.0 }],
            ..Default::default()
        };
        let cap = CliCaptureResult {
            files: vec![CliCapturedFile {
                path: staged.to_string_lossy().into_owned(),
                format: CliImageFormat::Png,
                width: 200,
                height: 100,
                scale: 2.0,
                bytes: 100,
                display_id: Some(3),
                window: None,
                matched_candidates: None,
            }],
            duration_ms: 5,
        };

        let res = run_measure_capture(CliMeasureSourceKind::Screen, &req, None, false, || Ok(cap))
            .unwrap();
        assert_eq!(res.source.path, None);
        assert_eq!(res.source.display_id, Some(3));
        assert!(!staged.exists());

        // With --keep
        let staged2 = tmp.path().join("staged2.png");
        write_synthetic_png(&staged2, None);
        let kept_target = tmp.path().join("kept/out.png");
        let cap2 = CliCaptureResult {
            files: vec![CliCapturedFile {
                path: staged2.to_string_lossy().into_owned(),
                format: CliImageFormat::Png,
                width: 200,
                height: 100,
                scale: 2.0,
                bytes: 100,
                display_id: Some(3),
                window: None,
                matched_candidates: None,
            }],
            duration_ms: 5,
        };
        let res_kept = run_measure_capture(
            CliMeasureSourceKind::Area,
            &req,
            Some(&OutputDestination::File(kept_target.clone())),
            false,
            || Ok(cap2),
        )
        .unwrap();
        assert_eq!(
            res_kept.source.path.as_deref(),
            Some(kept_target.to_string_lossy().as_ref())
        );
        assert!(kept_target.exists());
        assert!(!staged2.exists());
    }
}
