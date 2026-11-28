use std::collections::VecDeque;
use std::path::Path;

use image::{DynamicImage, GenericImageView, RgbaImage};
use snapshotty_core::{Rect, SnapshottyPaths};

use crate::error::{MediaError, MediaResult};

/// Outcome of evaluating whether a cutout subject can be safely auto-cropped.
#[derive(Debug, Clone, PartialEq)]
pub enum ForegroundAutoCropDecision {
    Suggested(Rect),
    Skipped(&'static str),
}

/// Heuristics governing automatic subject cropping after foreground extraction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ForegroundAutoCropPolicy {
    pub alpha_threshold: u8,
    pub edge_inset: u32,
    pub min_subject_px: u32,
    pub min_area_fraction: f64,
    pub min_reduction: f64,
}

impl Default for ForegroundAutoCropPolicy {
    fn default() -> Self {
        Self {
            alpha_threshold: 8,
            edge_inset: 2,
            min_subject_px: 24,
            min_area_fraction: 0.004,
            min_reduction: 0.08,
        }
    }
}

impl ForegroundAutoCropPolicy {
    /// Evaluates auto-crop on an `alpha_mask` (`width * height` bytes) with default policy thresholds.
    pub fn evaluate(alpha_mask: &[u8], width: u32, height: u32) -> ForegroundAutoCropDecision {
        Self::default().evaluate_mask(alpha_mask, width, height)
    }

    /// Evaluates auto-crop using this policy's configured thresholds.
    pub fn evaluate_mask(
        &self,
        alpha_mask: &[u8],
        width: u32,
        height: u32,
    ) -> ForegroundAutoCropDecision {
        if width == 0 || height == 0 || alpha_mask.len() < (width as usize) * (height as usize) {
            return ForegroundAutoCropDecision::Skipped("no_opaque_pixels");
        }

        let mut min_x = width;
        let mut min_y = height;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut found = false;

        for y in 0..height {
            let row = (y as usize) * (width as usize);
            for x in 0..width {
                if alpha_mask[row + x as usize] > self.alpha_threshold {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                    found = true;
                }
            }
        }

        if !found {
            return ForegroundAutoCropDecision::Skipped("no_opaque_pixels");
        }

        let subj_w = max_x - min_x + 1;
        let subj_h = max_y - min_y + 1;
        let total_area = (width as f64 * height as f64).max(1.0);
        let subj_area = subj_w as f64 * subj_h as f64;

        if subj_w < self.min_subject_px
            || subj_h < self.min_subject_px
            || (subj_area / total_area) < self.min_area_fraction
        {
            return ForegroundAutoCropDecision::Skipped("subject_too_small");
        }

        let right_edge = max_x + 1;
        let bottom_edge = max_y + 1;
        if min_x <= self.edge_inset
            || min_y <= self.edge_inset
            || right_edge >= width.saturating_sub(self.edge_inset)
            || bottom_edge >= height.saturating_sub(self.edge_inset)
        {
            return ForegroundAutoCropDecision::Skipped("touches_edge");
        }

        let max_dim = width.max(height) as f64;
        let padding = (0.01 * max_dim).clamp(2.0, 16.0).round() as u32;

        let x0 = min_x.saturating_sub(padding);
        let y0 = min_y.saturating_sub(padding);
        let x1 = (max_x + 1 + padding).min(width);
        let y1 = (max_y + 1 + padding).min(height);
        let padded_w = (x1 - x0) as f64;
        let padded_h = (y1 - y0) as f64;

        let width_reduction = 1.0 - (padded_w / width as f64);
        let height_reduction = 1.0 - (padded_h / height as f64);
        let area_reduction = 1.0 - ((padded_w * padded_h) / total_area);

        if width_reduction < self.min_reduction
            && height_reduction < self.min_reduction
            && area_reduction < self.min_reduction
        {
            return ForegroundAutoCropDecision::Skipped("not_meaningful");
        }

        ForegroundAutoCropDecision::Suggested(Rect::new(x0 as f64, y0 as f64, padded_w, padded_h))
    }
}

/// Result of extracting a foreground subject from an image.
#[derive(Debug, Clone)]
pub struct ForegroundCutoutResult {
    pub image: RgbaImage,
    pub auto_crop: ForegroundAutoCropDecision,
}

/// Foreground extraction service supporting optional `rten` saliency models
/// and deterministic border-seeded salient matting with soft edge feathering.
pub struct ForegroundCutoutService;

impl ForegroundCutoutService {
    pub fn extract_foreground(
        image: &DynamicImage,
        models_dir: Option<&Path>,
    ) -> MediaResult<ForegroundCutoutResult> {
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 {
            return Err(MediaError::ImageConversion("empty image".to_string()));
        }

        let resolved_models_dir = models_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| SnapshottyPaths::resolve().models_dir());
        let model_path = resolved_models_dir.join("foreground.rten");

        let alpha_mask = if model_path.is_file() {
            match Self::run_rten_saliency(image, &model_path) {
                Ok(mask) => mask,
                Err(_) => Self::border_seeded_matting(image),
            }
        } else {
            Self::border_seeded_matting(image)
        };

        let mut rgba = image.to_rgba8();
        let mut opaque_count = 0usize;
        for (idx, px) in rgba.pixels_mut().enumerate() {
            let a = alpha_mask[idx];
            if a > 8 {
                opaque_count += 1;
            }
            // Respect any pre-existing transparency if present.
            px[3] = ((px[3] as u16 * a as u16) / 255) as u8;
        }

        if opaque_count == 0 {
            return Err(MediaError::NoSubjectDetected);
        }

        let final_mask: Vec<u8> = rgba.pixels().map(|p| p[3]).collect();
        let auto_crop = ForegroundAutoCropPolicy::evaluate(&final_mask, width, height);

        Ok(ForegroundCutoutResult {
            image: rgba,
            auto_crop,
        })
    }

    fn run_rten_saliency(image: &DynamicImage, model_path: &Path) -> MediaResult<Vec<u8>> {
        use rten::Dimension;
        use rten_tensor::NdTensor;
        use rten_tensor::prelude::*;

        let model = rten::Model::load_file(model_path)
            .map_err(|e| MediaError::CutoutFailed(e.to_string()))?;

        let (orig_w, orig_h) = image.dimensions();
        let (in_h, in_w) = match model.input_shape(0) {
            Some(shape) if shape.len() == 4 => {
                let h = match shape[2] {
                    Dimension::Fixed(v) if v > 0 => v,
                    _ => 320,
                };
                let w = match shape[3] {
                    Dimension::Fixed(v) if v > 0 => v,
                    _ => 320,
                };
                (h, w)
            }
            _ => (320, 320),
        };

        let resized = image.resize_exact(
            in_w as u32,
            in_h as u32,
            image::imageops::FilterType::Triangle,
        );
        let rgb = resized.to_rgb8();
        let mean = [0.485f32, 0.456, 0.406];
        let std = [0.229f32, 0.224, 0.225];
        let plane_len = in_h * in_w;
        let mut data = vec![0.0f32; 3 * plane_len];
        for y in 0..in_h {
            for x in 0..in_w {
                let p = rgb.get_pixel(x as u32, y as u32);
                let idx = y * in_w + x;
                for c in 0..3 {
                    data[c * plane_len + idx] = ((p[c] as f32 / 255.0) - mean[c]) / std[c];
                }
            }
        }

        let input = NdTensor::from_data([1, 3, in_h, in_w], data);
        let output = model
            .run_one(input.view().into(), None)
            .map_err(|e| MediaError::CutoutFailed(e.to_string()))?;
        let tensor = output
            .into_tensor::<f32>()
            .ok_or_else(|| MediaError::CutoutFailed("unexpected output type".to_string()))?;
        let shape = tensor.shape();
        if shape.len() < 2 {
            return Err(MediaError::CutoutFailed(
                "invalid saliency output rank".to_string(),
            ));
        }
        let out_h = shape[shape.len() - 2];
        let out_w = shape[shape.len() - 1];
        let raw_slice = tensor.data().ok_or_else(|| {
            MediaError::CutoutFailed("non-contiguous saliency output tensor".to_string())
        })?;
        let plane = &raw_slice[..out_h * out_w];

        let mut min_v = f32::MAX;
        let mut max_v = f32::MIN;
        for &v in plane {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        let needs_sigmoid = min_v < 0.0 || max_v > 1.0;

        let prob_map: Vec<f32> = plane
            .iter()
            .map(|&v| {
                let p = if needs_sigmoid {
                    1.0 / (1.0 + (-v).exp())
                } else {
                    v
                };
                p.clamp(0.0, 1.0)
            })
            .collect();

        // Bilinearly upsample mask to original image dimensions
        let mut mask = vec![0u8; (orig_w * orig_h) as usize];
        for y in 0..orig_h {
            let fy = if orig_h > 1 {
                (y as f32 / (orig_h - 1) as f32) * (out_h.saturating_sub(1) as f32)
            } else {
                0.0
            };
            let y0 = (fy.floor() as usize).min(out_h - 1);
            let y1 = (y0 + 1).min(out_h - 1);
            let dy = fy - y0 as f32;
            for x in 0..orig_w {
                let fx = if orig_w > 1 {
                    (x as f32 / (orig_w - 1) as f32) * (out_w.saturating_sub(1) as f32)
                } else {
                    0.0
                };
                let x0 = (fx.floor() as usize).min(out_w - 1);
                let x1 = (x0 + 1).min(out_w - 1);
                let dx = fx - x0 as f32;
                let v00 = prob_map[y0 * out_w + x0];
                let v10 = prob_map[y0 * out_w + x1];
                let v01 = prob_map[y1 * out_w + x0];
                let v11 = prob_map[y1 * out_w + x1];
                let top = v00 * (1.0 - dx) + v10 * dx;
                let bot = v01 * (1.0 - dx) + v11 * dx;
                let val = (top * (1.0 - dy) + bot * dy).clamp(0.0, 1.0);
                mask[(y * orig_w + x) as usize] = (val * 255.0).round() as u8;
            }
        }
        Ok(mask)
    }

    /// Deterministic border-seeded salient foreground matting + soft edge feathering.
    fn border_seeded_matting(image: &DynamicImage) -> Vec<u8> {
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let len = (w as usize) * (h as usize);
        if len == 0 {
            return Vec::new();
        }

        // 1. Sample the 4 edges (top, bottom, left, right) to build 4 border color distributions
        let border_stats = Self::compute_four_border_distributions(&rgba);
        let max_spread = border_stats.iter().map(|d| d.spread).fold(0.0f32, f32::max);
        let bg_tol = (max_spread * 2.5 + 22.0).clamp(22.0, 56.0);
        let neighbor_step_tol = (bg_tol * 0.85).max(18.0);

        // 2. Compute each pixel's minimum distance to any border distribution
        let mut bg_dist = vec![0.0f32; len];
        for y in 0..h {
            for x in 0..w {
                let p = rgba.get_pixel(x, y);
                let mut min_d = f32::MAX;
                for dist in &border_stats {
                    let d =
                        color_distance_rgb(p[0], p[1], p[2], dist.mean_r, dist.mean_g, dist.mean_b);
                    if d < min_d {
                        min_d = d;
                    }
                }
                bg_dist[(y as usize) * (w as usize) + (x as usize)] = min_d;
            }
        }

        // 3. Flood connectivity seeded from the 4 borders
        let mut is_bg = vec![false; len];
        let mut queue = VecDeque::new();
        for x in 0..w {
            for &y in &[0u32, h - 1] {
                let idx = (y as usize) * (w as usize) + (x as usize);
                if !is_bg[idx] && bg_dist[idx] <= bg_tol {
                    is_bg[idx] = true;
                    queue.push_back((x, y));
                }
            }
        }
        for y in 0..h {
            for &x in &[0u32, w - 1] {
                let idx = (y as usize) * (w as usize) + (x as usize);
                if !is_bg[idx] && bg_dist[idx] <= bg_tol {
                    is_bg[idx] = true;
                    queue.push_back((x, y));
                }
            }
        }

        while let Some((cx, cy)) = queue.pop_front() {
            let cp = rgba.get_pixel(cx, cy);
            let neighbors = [
                (cx.wrapping_sub(1), cy, cx > 0),
                (cx + 1, cy, cx + 1 < w),
                (cx, cy.wrapping_sub(1), cy > 0),
                (cx, cy + 1, cy + 1 < h),
            ];
            for (nx, ny, valid) in neighbors {
                if !valid {
                    continue;
                }
                let nidx = (ny as usize) * (w as usize) + (nx as usize);
                if is_bg[nidx] {
                    continue;
                }
                let np = rgba.get_pixel(nx, ny);
                let step = color_distance_rgb(
                    cp[0],
                    cp[1],
                    cp[2],
                    np[0] as f32,
                    np[1] as f32,
                    np[2] as f32,
                );
                if bg_dist[nidx] <= bg_tol && step <= neighbor_step_tol {
                    is_bg[nidx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }

        // 4. Compute initial alpha + boundary band soft ramp
        let low_tol = bg_tol * 0.65;
        let high_tol = bg_tol * 1.45;
        let mut raw_alpha = vec![0.0f32; len];
        let mut near_boundary = vec![false; len];

        for y in 0..h {
            for x in 0..w {
                let idx = (y as usize) * (w as usize) + (x as usize);
                let cur_bg = is_bg[idx];
                let mut boundary = false;
                'nbr: for dy in -2i32..=2 {
                    for dx in -2i32..=2 {
                        let nx = x as i32 + dx;
                        let ny = y as i32 + dy;
                        if nx >= 0 && nx < w as i32 && ny >= 0 && ny < h as i32 {
                            let nidx = (ny as usize) * (w as usize) + (nx as usize);
                            if is_bg[nidx] != cur_bg {
                                boundary = true;
                                break 'nbr;
                            }
                        }
                    }
                }
                near_boundary[idx] = boundary;
                if boundary {
                    let t =
                        ((bg_dist[idx] - low_tol) / (high_tol - low_tol).max(1.0)).clamp(0.0, 1.0);
                    raw_alpha[idx] = if cur_bg { t * 0.5 } else { 0.5 + t * 0.5 };
                } else {
                    raw_alpha[idx] = if cur_bg { 0.0 } else { 1.0 };
                }
            }
        }

        // 5. Bilateral alpha smoothing along boundary band for soft edge feathering
        let mut smoothed = raw_alpha.clone();
        let sigma_color = 28.0f32;
        let two_sigma_c2 = 2.0 * sigma_color * sigma_color;
        for y in 0..h {
            for x in 0..w {
                let idx = (y as usize) * (w as usize) + (x as usize);
                if !near_boundary[idx] {
                    continue;
                }
                let cp = rgba.get_pixel(x, y);
                let mut weight_sum = 0.0f32;
                let mut alpha_sum = 0.0f32;
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let nx = x as i32 + dx;
                        let ny = y as i32 + dy;
                        if nx >= 0 && nx < w as i32 && ny >= 0 && ny < h as i32 {
                            let nidx = (ny as usize) * (w as usize) + (nx as usize);
                            let np = rgba.get_pixel(nx as u32, ny as u32);
                            let cdist = color_distance_rgb(
                                cp[0],
                                cp[1],
                                cp[2],
                                np[0] as f32,
                                np[1] as f32,
                                np[2] as f32,
                            );
                            let spatial_w = if dx == 0 && dy == 0 {
                                1.0
                            } else if dx == 0 || dy == 0 {
                                0.65
                            } else {
                                0.4
                            };
                            let color_w = (-(cdist * cdist) / two_sigma_c2).exp();
                            let w_total = spatial_w * color_w;
                            weight_sum += w_total;
                            alpha_sum += raw_alpha[nidx] * w_total;
                        }
                    }
                }
                if weight_sum > 0.0 {
                    smoothed[idx] = (alpha_sum / weight_sum).clamp(0.0, 1.0);
                }
            }
        }

        smoothed
            .into_iter()
            .map(|a| (a.clamp(0.0, 1.0) * 255.0).round() as u8)
            .collect()
    }

    fn compute_four_border_distributions(rgba: &RgbaImage) -> [BorderDistribution; 4] {
        let (w, h) = rgba.dimensions();
        let top_pts = (0..w).flat_map(|x| (0..2.min(h)).map(move |y| (x, y)));
        let bot_pts = (0..w).flat_map(|x| (h.saturating_sub(2)..h).map(move |y| (x, y)));
        let left_pts = (0..h).flat_map(|y| (0..2.min(w)).map(move |x| (x, y)));
        let right_pts = (0..h).flat_map(|y| (w.saturating_sub(2)..w).map(move |x| (x, y)));

        [
            Self::edge_distribution(rgba, top_pts),
            Self::edge_distribution(rgba, bot_pts),
            Self::edge_distribution(rgba, left_pts),
            Self::edge_distribution(rgba, right_pts),
        ]
    }

    fn edge_distribution<I>(rgba: &RgbaImage, coords: I) -> BorderDistribution
    where
        I: Iterator<Item = (u32, u32)>,
    {
        let mut samples = Vec::new();
        for (x, y) in coords {
            let p = rgba.get_pixel(x, y);
            samples.push([p[0] as f32, p[1] as f32, p[2] as f32]);
        }
        if samples.is_empty() {
            return BorderDistribution {
                mean_r: 255.0,
                mean_g: 255.0,
                mean_b: 255.0,
                spread: 0.0,
            };
        }
        let n = samples.len() as f32;
        let (mut sr, mut sg, mut sb) = (0.0f32, 0.0f32, 0.0f32);
        for s in &samples {
            sr += s[0];
            sg += s[1];
            sb += s[2];
        }
        let mr = sr / n;
        let mg = sg / n;
        let mb = sb / n;

        let mut var = 0.0f32;
        for s in &samples {
            let d = color_distance_rgb(s[0] as u8, s[1] as u8, s[2] as u8, mr, mg, mb);
            var += d * d;
        }
        BorderDistribution {
            mean_r: mr,
            mean_g: mg,
            mean_b: mb,
            spread: (var / n).sqrt(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BorderDistribution {
    mean_r: f32,
    mean_g: f32,
    mean_b: f32,
    spread: f32,
}

#[inline]
fn color_distance_rgb(r1: u8, g1: u8, b1: u8, r2: f32, g2: f32, b2: f32) -> f32 {
    let dr = r1 as f32 - r2;
    let dg = g1 as f32 - g2;
    let db = b1 as f32 - b2;
    // Weighted perceptual Euclidean RGB distance
    (0.299 * dr * dr + 0.587 * dg * dg + 0.114 * db * db).sqrt()
}
