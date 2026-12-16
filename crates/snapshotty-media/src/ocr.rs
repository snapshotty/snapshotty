use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine as _;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, Luma, Rgb, Rgba, RgbaImage};
use regex::Regex;
use serde::{Deserialize, Serialize};
use snapshotty_config::CustomOcrModel;
use snapshotty_core::{Rect, SnapshottyPaths};
use uuid::Uuid;

use crate::error::{MediaError, MediaResult};

const DEFAULT_TESSERACT_BIN: &str = "/usr/bin/tesseract";
const REMOTE_OCR_MAX_DIM: u32 = 1568;
const REMOTE_OCR_TIMEOUT_SECS: u64 = 60;

/// OCR recognition engine used to produce an `OcrResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OcrEngine {
    Builtin,
    Remote,
}

/// Content hint controlling OCR profile selection and recovery passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OcrContentType {
    #[default]
    InterfaceText,
    DenseDocument,
    Code,
}

/// Provider configuration for `OcrService::recognize`.
#[derive(Debug, Clone)]
pub enum OcrProviderConfig {
    Builtin {
        models_dir: Option<PathBuf>,
        tesseract_bin: Option<PathBuf>,
    },
    Remote {
        model: CustomOcrModel,
        api_key: Option<String>,
        timeout_secs: u64,
    },
}

impl Default for OcrProviderConfig {
    fn default() -> Self {
        Self::Builtin {
            models_dir: None,
            tesseract_bin: None,
        }
    }
}

impl OcrProviderConfig {
    /// Resolves a persisted selection string (`"builtin"` or `"custom:<uuid>"`)
    /// to a provider configuration, falling back to `Builtin` if missing.
    pub fn from_selection<F>(
        selected_model: &str,
        custom_models: &[CustomOcrModel],
        api_key_lookup: F,
        models_dir: Option<PathBuf>,
    ) -> Self
    where
        F: Fn(&Uuid) -> Option<String>,
    {
        if let Some(raw_uuid) = selected_model.trim().strip_prefix("custom:")
            && let Ok(id) = Uuid::parse_str(raw_uuid)
            && let Some(model) = custom_models.iter().find(|m| m.id == id)
        {
            let api_key = api_key_lookup(&model.id);
            return Self::Remote {
                model: model.clone(),
                api_key,
                timeout_secs: REMOTE_OCR_TIMEOUT_SECS,
            };
        }
        Self::Builtin {
            models_dir,
            tesseract_bin: None,
        }
    }
}

/// Recognized word with bounding box in top-left image pixel coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub bounds: Rect,
    pub confidence: f32,
}

/// Recognized line of text with bounding box in top-left image pixel coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub bounds: Rect,
    pub confidence: f32,
    pub words: Vec<OcrWord>,
}

/// Positioned text block in top-left image coordinates for Auto Translate & Highlighter Snap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrTextBlock {
    pub text: String,
    pub bounds: Rect,
    pub row_bounds: Vec<Rect>,
}

impl OcrTextBlock {
    /// Average height of a single visual row inside this block, in image pixels.
    pub fn row_height(&self) -> f64 {
        if self.row_bounds.is_empty() {
            return self.bounds.height;
        }
        self.row_bounds.iter().map(|r| r.height).sum::<f64>() / self.row_bounds.len() as f64
    }
}

/// Complete OCR output including reflowed text, layout blocks, links, and QR payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrResult {
    pub engine: OcrEngine,
    pub profile_id: String,
    pub text: String,
    pub blocks: Vec<OcrTextBlock>,
    pub words: Vec<OcrWord>,
    pub lines: Vec<OcrLine>,
    pub links: Vec<String>,
    pub qr_payloads: Vec<String>,
    pub confidence: f32,
}

/// Classification of a decoded QR payload (diagnostic only; never triggers side effects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QrPayloadClassification {
    PlainText,
    WebUrl {
        scheme: String,
        host: Option<String>,
    },
    UrlScheme(String),
}

/// Single QR detection with bounding box in top-left image coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QrCodeDetection {
    pub payload: String,
    pub bounds: Rect,
    pub classification: QrPayloadClassification,
}

/// QR detection service backed by `rqrr` on grayscale luminance images.
pub struct QrCodeService;

impl QrCodeService {
    /// Detects and decodes QR payloads in reading order, deduplicated.
    /// Passive only: never opens URLs or writes file URLs.
    pub fn detect(image: &DynamicImage) -> Vec<String> {
        Self::detect_detailed(image)
            .into_iter()
            .map(|d| d.payload)
            .collect()
    }

    /// Detects QR codes with bounding boxes and passive payload classification.
    pub fn detect_detailed(image: &DynamicImage) -> Vec<QrCodeDetection> {
        let luma = image.to_luma8();
        let mut detections = Self::detect_on_luma(&luma, 1.0);

        if detections.is_empty()
            && luma.width() > 0
            && luma.height() > 0
            && luma.width().max(luma.height()) <= 1024
        {
            let upscaled = image::imageops::resize(
                &luma,
                luma.width() * 2,
                luma.height() * 2,
                FilterType::Nearest,
            );
            detections = Self::detect_on_luma(&upscaled, 0.5);
        }

        detections.sort_by(|lhs, rhs| {
            let vertical_delta = (lhs.bounds.center().y - rhs.bounds.center().y).abs();
            let row_tolerance = lhs.bounds.height.max(rhs.bounds.height) * 0.6;
            if vertical_delta > row_tolerance {
                lhs.bounds.min_y().total_cmp(&rhs.bounds.min_y())
            } else {
                lhs.bounds.min_x().total_cmp(&rhs.bounds.min_x())
            }
        });

        let mut seen = HashSet::new();
        detections
            .into_iter()
            .filter(|d| seen.insert(d.payload.clone()))
            .collect()
    }

    fn detect_on_luma(luma: &image::GrayImage, coord_scale: f64) -> Vec<QrCodeDetection> {
        let mut prepared = rqrr::PreparedImage::prepare(luma.clone());
        let grids = prepared.detect_grids();
        let mut detections = Vec::new();

        for grid in grids {
            if let Ok((_meta, content)) = grid.decode() {
                if content.trim().is_empty() {
                    continue;
                }
                let bounds = Self::bounds_from_points(&grid.bounds, coord_scale);
                let classification = Self::classify_payload(&content);
                detections.push(QrCodeDetection {
                    payload: content,
                    bounds,
                    classification,
                });
            }
        }
        detections
    }

    fn bounds_from_points(points: &[rqrr::Point; 4], scale: f64) -> Rect {
        let mut min_x = f64::MAX;
        let mut min_y = f64::MAX;
        let mut max_x = f64::MIN;
        let mut max_y = f64::MIN;
        for pt in points {
            let x = pt.x as f64 * scale;
            let y = pt.y as f64 * scale;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        Rect::new(
            min_x,
            min_y,
            (max_x - min_x).max(1.0),
            (max_y - min_y).max(1.0),
        )
    }

    /// Classifies payload without executing or opening any URI.
    pub fn classify_payload(payload: &str) -> QrPayloadClassification {
        let trimmed = payload.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"))
        {
            let scheme = if lower.starts_with("https://") {
                "https".to_string()
            } else {
                "http".to_string()
            };
            let host = rest
                .split(['/', '?', '#'])
                .next()
                .filter(|h| !h.is_empty())
                .map(|h| h.to_string());
            return QrPayloadClassification::WebUrl { scheme, host };
        }
        if let Some(idx) = trimmed.find("://") {
            let scheme = &trimmed[..idx];
            if !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                return QrPayloadClassification::UrlScheme(scheme.to_ascii_lowercase());
            }
        }
        QrPayloadClassification::PlainText
    }
}

/// Passive deduplicating composer merging OCR text and QR payloads.
pub struct OcrQrPayloadComposer;

impl OcrQrPayloadComposer {
    pub fn compose(
        recognized_text: Option<&str>,
        qr_payloads: &[String],
        qr_section_title: &str,
    ) -> Option<String> {
        let text = recognized_text.map(str::trim).unwrap_or("");
        let mut seen = HashSet::new();
        let mut unique_qr = Vec::new();
        for payload in qr_payloads {
            let trimmed = payload.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !text.is_empty() && text.contains(payload.as_str()) {
                continue;
            }
            if seen.insert(payload.clone()) {
                unique_qr.push(payload.clone());
            }
        }

        if text.is_empty() {
            if unique_qr.is_empty() {
                return None;
            }
            if unique_qr.len() == 1 {
                return Some(unique_qr.remove(0));
            }
            return Some(format!("{qr_section_title}:\n{}", unique_qr.join("\n")));
        }

        if unique_qr.is_empty() {
            Some(text.to_string())
        } else {
            Some(format!(
                "{text}\n\n{qr_section_title}:\n{}",
                unique_qr.join("\n")
            ))
        }
    }
}

/// Detects up to 3 unique `http://` / `https://` URLs inside OCR text.
pub struct OcrLinkDetector;

impl OcrLinkDetector {
    pub const MAX_DETECTED_LINKS: usize = 3;

    pub fn detect_web_links(text: &str, limit: usize) -> Vec<String> {
        if limit == 0 || text.is_empty() {
            return Vec::new();
        }
        static URL_RE: OnceLock<Regex> = OnceLock::new();
        let re = URL_RE.get_or_init(|| {
            Regex::new(r#"(?i)\bhttps?://[^\s<>"'`)\]}]+"#).expect("valid URL regex")
        });

        let mut seen_keys = HashSet::new();
        let mut links = Vec::new();

        for mat in re.find_iter(text) {
            let raw = mat
                .as_str()
                .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            if let Some(key) = Self::dedupe_key(raw)
                && seen_keys.insert(key)
            {
                links.push(raw.to_string());
                if links.len() >= limit {
                    break;
                }
            }
        }
        links
    }

    pub fn display_string(url: &str) -> String {
        let lower = url.to_ascii_lowercase();
        let stripped = if lower.starts_with("https://") {
            &url[8..]
        } else if lower.starts_with("http://") {
            &url[7..]
        } else {
            url
        };
        stripped.strip_suffix('/').unwrap_or(stripped).to_string()
    }

    fn dedupe_key(url: &str) -> Option<String> {
        let lower = url.to_ascii_lowercase();
        let (scheme, rest) = if let Some(r) = lower.strip_prefix("https://") {
            ("https", r)
        } else {
            let r = lower.strip_prefix("http://")?;
            ("http", r)
        };
        let orig_rest = &url[scheme.len() + 3..];
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = &rest[..host_end];
        if host.is_empty() {
            return None;
        }
        let tail = &orig_rest[host_end..];
        let mut key = format!("{scheme}://{host}{tail}");
        if key.ends_with('/') {
            key.pop();
        }
        Some(key)
    }
}

/// Rebuilds readable paragraphs, lists, and positioned layout blocks from OCR lines
/// whose bounding boxes use top-left image pixel coordinates.
pub struct OcrTextLayoutFormatter {
    image_width: f64,
    prefers_cjk: bool,
}

#[derive(Debug, Clone)]
struct LayoutRow {
    text: String,
    bounds: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    ListItem,
    Prose,
}

struct SplitBlock {
    kind: BlockKind,
    rows: Vec<LayoutRow>,
}

impl OcrTextLayoutFormatter {
    pub fn new(image_width: f64, _image_height: f64, prefers_cjk: bool) -> Self {
        Self {
            image_width: image_width.max(1.0),
            prefers_cjk,
        }
    }

    pub fn format_text(&self, lines: &[OcrLine]) -> String {
        let filtered = self.dropping_edge_fragments(lines);
        let rows = self.merge_rows(&filtered);
        self.group_paragraphs(&rows)
            .into_iter()
            .map(|para| self.format_paragraph(&para))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Multi-column-safe positioned block grouping for Auto Translate & Highlighter Snap.
    pub fn blocks(&self, lines: &[OcrLine]) -> Vec<OcrTextBlock> {
        let filtered = self.dropping_edge_fragments(lines);
        let rows = self.merge_layout_rows(&filtered);
        self.group_layout_paragraphs(&rows)
            .into_iter()
            .flat_map(|para| self.layout_blocks(&para))
            .collect()
    }

    fn dropping_edge_fragments(&self, lines: &[OcrLine]) -> Vec<OcrLine> {
        if lines.len() <= 1 {
            return lines.to_vec();
        }
        lines
            .iter()
            .filter(|line| {
                let text = line.text.trim();
                let min_x_norm = line.bounds.min_x() / self.image_width;
                if text.chars().count() > 1 || min_x_norm < 0.95 {
                    return true;
                }
                let shares_row = lines.iter().any(|other| {
                    other.bounds != line.bounds
                        && other.bounds.max_x() < line.bounds.min_x()
                        && Self::is_same_row(other.bounds, line.bounds)
                });
                !shares_row
            })
            .cloned()
            .collect()
    }

    fn merge_rows(&self, lines: &[OcrLine]) -> Vec<LayoutRow> {
        let mut rows: Vec<LayoutRow> = Vec::new();
        for line in lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(last) = rows.last_mut()
                && Self::is_same_row(last.bounds, line.bounds)
            {
                last.text = self.join(&last.text, text, None);
                last.bounds = last.bounds.union(line.bounds);
            } else {
                rows.push(LayoutRow {
                    text: text.to_string(),
                    bounds: line.bounds,
                });
            }
        }
        rows
    }

    fn merge_layout_rows(&self, lines: &[OcrLine]) -> Vec<LayoutRow> {
        let mut rows: Vec<LayoutRow> = Vec::new();
        for line in lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(last) = rows.last_mut()
                && Self::is_same_row(last.bounds, line.bounds)
            {
                let gap = line.bounds.min_x() - last.bounds.max_x();
                let height = last.bounds.height.max(line.bounds.height);
                if gap <= height * 1.2 {
                    last.text = self.join(&last.text, text, None);
                    last.bounds = last.bounds.union(line.bounds);
                    continue;
                }
            }
            rows.push(LayoutRow {
                text: text.to_string(),
                bounds: line.bounds,
            });
        }
        rows
    }

    fn is_same_row(lhs: Rect, rhs: Rect) -> bool {
        (lhs.center().y - rhs.center().y).abs() <= lhs.height.max(rhs.height) * 0.6
    }

    fn group_paragraphs(&self, rows: &[LayoutRow]) -> Vec<Vec<LayoutRow>> {
        let Some(first) = rows.first() else {
            return Vec::new();
        };
        let avg_height = rows.iter().map(|r| r.bounds.height).sum::<f64>() / rows.len() as f64;
        let mut paragraphs = Vec::new();
        let mut current = vec![first.clone()];

        for row in rows.iter().skip(1) {
            if let Some(prev) = current.last() {
                let gap = row.bounds.min_y() - prev.bounds.max_y();
                let threshold =
                    (avg_height * 0.75).max(prev.bounds.height.max(row.bounds.height) * 0.68);
                if gap > threshold {
                    paragraphs.push(current);
                    current = vec![row.clone()];
                } else {
                    current.push(row.clone());
                }
            }
        }
        paragraphs.push(current);
        paragraphs
    }

    fn group_layout_paragraphs(&self, rows: &[LayoutRow]) -> Vec<Vec<LayoutRow>> {
        let mut paragraphs: Vec<Vec<LayoutRow>> = Vec::new();
        for row in rows {
            let found_idx = paragraphs.iter().rposition(|para| {
                let Some(prev) = para.last() else {
                    return false;
                };
                let height = prev.bounds.height.max(row.bounds.height).max(1.0);
                let gap = row.bounds.min_y() - prev.bounds.max_y();
                if gap < -height * 0.3 || gap > height * 0.75 {
                    return false;
                }
                let min_h = prev.bounds.height.min(row.bounds.height).max(1e-6);
                if height / min_h > 1.4 {
                    return false;
                }
                let overlap = prev.bounds.max_x().min(row.bounds.max_x())
                    - prev.bounds.min_x().max(row.bounds.min_x());
                let left_aligned = (prev.bounds.min_x() - row.bounds.min_x()).abs() <= height * 1.5;
                overlap > 0.0
                    && (left_aligned || overlap >= prev.bounds.width.min(row.bounds.width) * 0.6)
            });

            if let Some(idx) = found_idx {
                paragraphs[idx].push(row.clone());
            } else {
                paragraphs.push(vec![row.clone()]);
            }
        }
        paragraphs
    }

    fn format_paragraph(&self, rows: &[LayoutRow]) -> String {
        let blocks = self.split_blocks(rows);
        let has_list = blocks.iter().any(|b| b.kind == BlockKind::ListItem);
        let para_min_x = rows
            .iter()
            .map(|r| r.bounds.min_x())
            .fold(f64::MAX, f64::min);
        let para_max_x = rows
            .iter()
            .map(|r| r.bounds.max_x())
            .fold(f64::MIN, f64::max);

        blocks
            .into_iter()
            .map(|block| match block.kind {
                BlockKind::ListItem => Self::normalizing_bullet_marker(&self.reflow(&block.rows)),
                BlockKind::Prose => {
                    if !has_list && !self.should_reflow_prose(&block.rows) {
                        block
                            .rows
                            .iter()
                            .map(|r| r.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        self.reflow_keeping_hard_breaks(&block.rows, para_min_x, para_max_x)
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn layout_blocks(&self, rows: &[LayoutRow]) -> Vec<OcrTextBlock> {
        let blocks = self.split_blocks(rows);
        let has_list = blocks.iter().any(|b| b.kind == BlockKind::ListItem);
        let para_min_x = rows
            .iter()
            .map(|r| r.bounds.min_x())
            .fold(f64::MAX, f64::min);
        let para_max_x = rows
            .iter()
            .map(|r| r.bounds.max_x())
            .fold(f64::MIN, f64::max);

        let mut out = Vec::new();
        for block in blocks {
            match block.kind {
                BlockKind::ListItem => {
                    out.push(Self::make_block(self.reflow(&block.rows), &block.rows));
                }
                BlockKind::Prose => {
                    if !has_list && !self.should_reflow_prose(&block.rows) {
                        for r in block.rows {
                            out.push(Self::make_block(r.text.clone(), &[r]));
                        }
                    } else {
                        let text =
                            self.reflow_keeping_hard_breaks(&block.rows, para_min_x, para_max_x);
                        out.push(Self::make_block(text, &block.rows));
                    }
                }
            }
        }
        out
    }

    fn make_block(text: String, rows: &[LayoutRow]) -> OcrTextBlock {
        let mut union_rect = rows.first().map(|r| r.bounds).unwrap_or(Rect::ZERO);
        for row in rows.iter().skip(1) {
            union_rect = union_rect.union(row.bounds);
        }
        OcrTextBlock {
            text,
            bounds: union_rect,
            row_bounds: rows.iter().map(|r| r.bounds).collect(),
        }
    }

    fn split_blocks(&self, rows: &[LayoutRow]) -> Vec<SplitBlock> {
        let mut blocks: Vec<SplitBlock> = Vec::new();
        for row in rows {
            if Self::starts_with_list_marker(&row.text) {
                blocks.push(SplitBlock {
                    kind: BlockKind::ListItem,
                    rows: vec![row.clone()],
                });
                continue;
            }
            if let Some(last) = blocks.last_mut() {
                let continues = match last.kind {
                    BlockKind::ListItem => {
                        let indent = row.bounds.min_x() - last.rows[0].bounds.min_x();
                        indent > row.bounds.height * 0.35
                    }
                    BlockKind::Prose => true,
                };
                if continues {
                    last.rows.push(row.clone());
                    continue;
                }
            }
            blocks.push(SplitBlock {
                kind: BlockKind::Prose,
                rows: vec![row.clone()],
            });
        }
        blocks
    }

    fn should_reflow_prose(&self, rows: &[LayoutRow]) -> bool {
        if rows.len() <= 1 {
            return false;
        }
        let avg_width_norm = (rows.iter().map(|r| r.bounds.width).sum::<f64>() / rows.len() as f64)
            / self.image_width;
        let combined: String = rows.iter().map(|r| r.text.as_str()).collect();
        if self.is_likely_cjk(&combined) {
            return avg_width_norm >= 0.24 || rows.len() >= 3;
        }
        let longest_row = rows
            .iter()
            .map(|r| meaningful_character_count(&r.text))
            .max()
            .unwrap_or(0);
        avg_width_norm >= 0.36 || longest_row >= 28 || rows.len() >= 4
    }

    fn reflow_keeping_hard_breaks(
        &self,
        rows: &[LayoutRow],
        para_min_x: f64,
        para_max_x: f64,
    ) -> String {
        let width = (para_max_x - para_min_x).max(0.0);
        let mut lines: Vec<Vec<LayoutRow>> = Vec::new();
        for row in rows {
            let break_here = lines.last().and_then(|grp| grp.last()).is_some_and(|prev| {
                Self::ends_sentence(&prev.text) && prev.bounds.max_x() < para_max_x - width * 0.15
            });
            if break_here || lines.is_empty() {
                lines.push(vec![row.clone()]);
            } else if let Some(last) = lines.last_mut() {
                last.push(row.clone());
            }
        }
        lines
            .into_iter()
            .map(|grp| self.reflow(&grp))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn reflow(&self, rows: &[LayoutRow]) -> String {
        let combined: String = rows.iter().map(|r| r.text.as_str()).collect();
        let is_cjk = self.is_likely_cjk(&combined);
        let mut out = String::new();
        for row in rows {
            if out.is_empty() {
                out.push_str(&row.text);
            } else {
                out = self.join(&out, &row.text, Some(is_cjk));
            }
        }
        out
    }

    fn join(&self, lhs: &str, rhs: &str, cjk: Option<bool>) -> String {
        let is_cjk = cjk.unwrap_or_else(|| {
            let mut joined = String::with_capacity(lhs.len() + rhs.len());
            joined.push_str(lhs);
            joined.push_str(rhs);
            self.is_likely_cjk(&joined)
        });
        if is_cjk {
            return format!("{lhs}{rhs}");
        }
        if let Some(stem) = lhs.strip_suffix('-')
            && rhs.chars().next().is_some_and(|c| c.is_lowercase())
        {
            return format!("{stem}{rhs}");
        }
        if rhs
            .chars()
            .next()
            .is_some_and(|c| matches!(c, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '%'))
        {
            return format!("{lhs}{rhs}");
        }
        format!("{lhs} {rhs}")
    }

    pub fn starts_with_list_marker(text: &str) -> bool {
        static LIST_RE: OnceLock<Regex> = OnceLock::new();
        let re = LIST_RE.get_or_init(|| {
            Regex::new(
                r#"^\s*(?:[•·▪▫◦‣●○■□➢➤►▶✓✔☐☑]\s*|[-–—*+]\s+|\(?\d{1,3}[.)]\s+|\(?[a-z][.)]\s+|[①-⑳])"#,
            )
            .expect("valid list regex")
        });
        re.is_match(text)
    }

    pub fn normalizing_bullet_marker(text: &str) -> String {
        static BULLET_RE: OnceLock<Regex> = OnceLock::new();
        let re = BULLET_RE.get_or_init(|| {
            Regex::new(r#"^\s*(?:[•·▪▫◦‣●○■□➢➤►▶✓✔☐☑]\s*|[-–—*+]\s+)"#).expect("valid bullet regex")
        });
        if let Some(m) = re.find(text) {
            format!("- {}", &text[m.end()..])
        } else {
            text.to_string()
        }
    }

    fn ends_sentence(text: &str) -> bool {
        text.trim_end()
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | '。' | '！' | '？' | '：' | '…'))
    }

    fn is_likely_cjk(&self, text: &str) -> bool {
        self.prefers_cjk
            || cjk_character_count(text) >= (meaningful_character_count(text) / 3).max(6)
    }
}

/// Normalizes upright vertical CJK glyph columns into horizontal strips for OCR recovery.
pub struct VerticalCjkTextNormalizer;

#[derive(Debug, Clone, Copy)]
struct RgbSample {
    r: i32,
    g: i32,
    b: i32,
}

impl RgbSample {
    fn luminance(self) -> i32 {
        ((self.r as f64 * 0.299) + (self.g as f64 * 0.587) + (self.b as f64 * 0.114)) as i32
    }
}

#[derive(Debug, Clone, Copy)]
struct ForegroundRow {
    y: u32,
    has_ink: bool,
    min_x: u32,
    max_x: u32,
}

#[derive(Debug, Clone, Copy)]
struct GlyphBand {
    start_y: u32,
    end_y: u32,
    min_x: u32,
    max_x: u32,
}

impl GlyphBand {
    fn width(self) -> u32 {
        self.max_x - self.min_x + 1
    }

    fn height(self) -> u32 {
        self.end_y - self.start_y + 1
    }

    fn trimming_trailing_gap(self, gap: u32) -> Self {
        Self {
            start_y: self.start_y,
            end_y: self.end_y.saturating_sub(gap).max(self.start_y),
            min_x: self.min_x,
            max_x: self.max_x,
        }
    }

    fn merged(self, other: Self) -> Self {
        Self {
            start_y: self.start_y.min(other.start_y),
            end_y: self.end_y.max(other.end_y),
            min_x: self.min_x.min(other.min_x),
            max_x: self.max_x.max(other.max_x),
        }
    }

    fn padded(self, padding: u32, image_width: u32, image_height: u32) -> Self {
        Self {
            start_y: self.start_y.saturating_sub(padding),
            end_y: (self.end_y + padding).min(image_height - 1),
            min_x: self.min_x.saturating_sub(padding),
            max_x: (self.max_x + padding).min(image_width - 1),
        }
    }
}

impl VerticalCjkTextNormalizer {
    pub fn normalized_image(image: &DynamicImage) -> Option<DynamicImage> {
        let (width, height) = image.dimensions();
        if (height as f64) < (width as f64) * 1.35 || width < 16 || height < 64 {
            return None;
        }
        let rgba = image.to_rgba8();
        let bg = Self::estimated_background_color(&rgba);
        let row_data = Self::foreground_rows(&rgba, bg);
        let bands = Self::merge_detached_glyph_strokes(Self::row_bands(&row_data, height));
        if !(2..=32).contains(&bands.len()) {
            return None;
        }

        let crop_padding = (width.min(height) / 48).max(3);
        let padded_bands: Vec<GlyphBand> = bands
            .into_iter()
            .map(|b| b.padded(crop_padding, width, height))
            .collect();
        if !Self::has_cjk_like_glyph_bands(&padded_bands) {
            return None;
        }

        let tallest_band = padded_bands.iter().map(|b| b.height()).max().unwrap_or(0);
        if tallest_band < 8 {
            return None;
        }

        let outer_padding = (tallest_band / 5).max(10);
        let inter_glyph_gap = (tallest_band / 6).max(8);
        let normalized_width: u32 = outer_padding * 2
            + padded_bands.iter().map(|b| b.width()).sum::<u32>()
            + inter_glyph_gap * (padded_bands.len().saturating_sub(1) as u32);
        let normalized_height = tallest_band + outer_padding * 2;
        if normalized_width <= normalized_height {
            return None;
        }

        let bg_px = Rgba([
            bg.r.clamp(0, 255) as u8,
            bg.g.clamp(0, 255) as u8,
            bg.b.clamp(0, 255) as u8,
            255,
        ]);
        let mut out = RgbaImage::from_pixel(normalized_width, normalized_height, bg_px);

        let mut x_cursor = outer_padding;
        for band in padded_bands {
            let y_offset = (normalized_height - band.height()) / 2;
            for by in 0..band.height() {
                for bx in 0..band.width() {
                    let px = *rgba.get_pixel(band.min_x + bx, band.start_y + by);
                    out.put_pixel(x_cursor + bx, y_offset + by, px);
                }
            }
            x_cursor += band.width() + inter_glyph_gap;
        }

        Some(DynamicImage::ImageRgba8(out))
    }

    fn estimated_background_color(rgba: &RgbaImage) -> RgbSample {
        let (w, h) = rgba.dimensions();
        let step = (w.min(h) / 80).max(1);
        let mut r_sum = 0i64;
        let mut g_sum = 0i64;
        let mut b_sum = 0i64;
        let mut count = 0i64;

        let mut add = |x: u32, y: u32| {
            let px = rgba.get_pixel(x, y);
            r_sum += px[0] as i64;
            g_sum += px[1] as i64;
            b_sum += px[2] as i64;
            count += 1;
        };

        for x in (0..w).step_by(step as usize) {
            add(x, 0);
            add(x, h - 1);
        }
        for y in (0..h).step_by(step as usize) {
            add(0, y);
            add(w - 1, y);
        }

        if count == 0 {
            RgbSample {
                r: 255,
                g: 255,
                b: 255,
            }
        } else {
            RgbSample {
                r: (r_sum / count) as i32,
                g: (g_sum / count) as i32,
                b: (b_sum / count) as i32,
            }
        }
    }

    fn foreground_rows(rgba: &RgbaImage, bg: RgbSample) -> Vec<ForegroundRow> {
        let (w, h) = rgba.dimensions();
        let min_ink = (w / 25).max(2);
        let bg_lum = bg.luminance();
        (0..h)
            .map(|y| {
                let mut ink_count = 0u32;
                let mut min_x = w;
                let mut max_x = 0u32;
                for x in 0..w {
                    let p = rgba.get_pixel(x, y);
                    let sample = RgbSample {
                        r: p[0] as i32,
                        g: p[1] as i32,
                        b: p[2] as i32,
                    };
                    let color_dist =
                        (sample.r - bg.r).abs() + (sample.g - bg.g).abs() + (sample.b - bg.b).abs();
                    let lum_delta = (sample.luminance() - bg_lum).abs();
                    if color_dist >= 58 || lum_delta >= 34 {
                        ink_count += 1;
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                    }
                }
                let has_ink = ink_count >= min_ink;
                ForegroundRow {
                    y,
                    has_ink,
                    min_x: if has_ink { min_x } else { w },
                    max_x: if has_ink { max_x } else { 0 },
                }
            })
            .collect()
    }

    fn row_bands(row_data: &[ForegroundRow], image_height: u32) -> Vec<GlyphBand> {
        let mergeable_gap = (image_height / 80).max(3);
        let min_band_height = (image_height / 96).max(6);
        let mut bands = Vec::new();
        let mut active: Option<GlyphBand> = None;
        let mut empty_rows = 0u32;

        for row in row_data {
            if row.has_ink {
                if let Some(mut band) = active {
                    band.end_y = row.y;
                    band.min_x = band.min_x.min(row.min_x);
                    band.max_x = band.max_x.max(row.max_x);
                    active = Some(band);
                } else {
                    active = Some(GlyphBand {
                        start_y: row.y,
                        end_y: row.y,
                        min_x: row.min_x,
                        max_x: row.max_x,
                    });
                }
                empty_rows = 0;
            } else if let Some(band) = active {
                empty_rows += 1;
                if empty_rows > mergeable_gap {
                    let finished = band.trimming_trailing_gap(empty_rows);
                    if finished.height() >= min_band_height {
                        bands.push(finished);
                    }
                    active = None;
                    empty_rows = 0;
                }
            }
        }

        if let Some(band) = active {
            let finished = band.trimming_trailing_gap(empty_rows);
            if finished.height() >= min_band_height {
                bands.push(finished);
            }
        }
        bands
    }

    fn merge_detached_glyph_strokes(bands: Vec<GlyphBand>) -> Vec<GlyphBand> {
        if bands.len() <= 2 {
            return bands;
        }
        let mut sorted_heights: Vec<u32> = bands.iter().map(|b| b.height()).collect();
        sorted_heights.sort_unstable();
        let median_height = sorted_heights[sorted_heights.len() / 2];
        let small_stroke_h = ((median_height as f64) * 0.45) as u32;
        let small_stroke_h = small_stroke_h.max(6);
        let close_gap = ((median_height as f64) * 0.35) as u32;
        let close_gap = close_gap.max(8);
        let max_merged_h = (median_height + close_gap).max(((median_height as f64) * 1.9) as u32);

        let mut merged = Vec::new();
        let mut i = 0;
        while i < bands.len() {
            let mut current = bands[i];
            while i + 1 < bands.len() {
                let next = bands[i + 1];
                let gap = next.start_y.saturating_sub(current.end_y + 1);
                let has_small =
                    current.height() <= small_stroke_h || next.height() <= small_stroke_h;
                let merged_h = next.end_y - current.start_y + 1;
                if has_small && gap <= close_gap && merged_h <= max_merged_h {
                    current = current.merged(next);
                    i += 1;
                } else {
                    break;
                }
            }
            merged.push(current);
            i += 1;
        }
        merged
    }

    fn has_cjk_like_glyph_bands(bands: &[GlyphBand]) -> bool {
        let glyph_like = bands
            .iter()
            .filter(|b| {
                b.width() >= 8
                    && b.height() >= 8
                    && (0.35..=1.75).contains(&(b.width() as f64 / b.height() as f64))
            })
            .count();
        glyph_like >= ((bands.len() as f64 * 0.65).ceil() as usize).max(2)
    }
}

/// OCR service coordinating local Tesseract + `ocrs` and remote OpenAI-compatible OCR.
pub struct OcrService;

impl OcrService {
    /// Recognizes text (and optionally QR payloads) in `image`.
    pub fn recognize(
        image: &DynamicImage,
        language: Option<&str>,
        provider: &OcrProviderConfig,
        include_qr: bool,
    ) -> MediaResult<OcrResult> {
        Self::recognize_internal(
            image,
            language,
            OcrContentType::InterfaceText,
            provider,
            include_qr,
            true,
        )
    }

    /// Recognizes text with an explicit content-type hint.
    pub fn recognize_with_content_type(
        image: &DynamicImage,
        language: Option<&str>,
        content_type: OcrContentType,
        provider: &OcrProviderConfig,
        include_qr: bool,
    ) -> MediaResult<OcrResult> {
        Self::recognize_internal(image, language, content_type, provider, include_qr, true)
    }

    /// Positioned layout OCR for Auto Translate & Highlighter Snap.
    /// Always runs locally without geometry-changing passes so every returned box
    /// maps directly onto `image` coordinates.
    pub fn recognize_layout(
        image: &DynamicImage,
        language: Option<&str>,
        models_dir: Option<&Path>,
    ) -> MediaResult<OcrResult> {
        let provider = OcrProviderConfig::Builtin {
            models_dir: models_dir.map(Path::to_path_buf),
            tesseract_bin: None,
        };
        Self::recognize_internal(
            image,
            language,
            OcrContentType::InterfaceText,
            &provider,
            false,
            false,
        )
    }

    fn recognize_internal(
        image: &DynamicImage,
        language: Option<&str>,
        content_type: OcrContentType,
        provider: &OcrProviderConfig,
        include_qr: bool,
        allows_geometry_changing_recovery: bool,
    ) -> MediaResult<OcrResult> {
        let qr_payloads = if include_qr {
            QrCodeService::detect(image)
        } else {
            Vec::new()
        };

        match provider {
            OcrProviderConfig::Remote {
                model,
                api_key,
                timeout_secs,
            } => {
                let mut res = Self::recognize_remote(
                    image,
                    content_type,
                    model,
                    api_key.as_deref(),
                    (*timeout_secs).max(1),
                )?;
                res.qr_payloads = qr_payloads;
                Ok(res)
            }
            OcrProviderConfig::Builtin {
                models_dir,
                tesseract_bin,
            } => {
                let resolved_models_dir = models_dir
                    .clone()
                    .unwrap_or_else(|| SnapshottyPaths::resolve().models_dir());
                let tess_bin = tesseract_bin
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_TESSERACT_BIN));

                match Self::recognize_builtin(
                    image,
                    language,
                    content_type,
                    &tess_bin,
                    &resolved_models_dir,
                    allows_geometry_changing_recovery,
                ) {
                    Ok(mut res) => {
                        res.qr_payloads = qr_payloads;
                        Ok(res)
                    }
                    Err(MediaError::NoTextFound) if !qr_payloads.is_empty() => Ok(OcrResult {
                        engine: OcrEngine::Builtin,
                        profile_id: "qr-only".to_string(),
                        text: String::new(),
                        blocks: Vec::new(),
                        words: Vec::new(),
                        lines: Vec::new(),
                        links: Vec::new(),
                        qr_payloads,
                        confidence: 1.0,
                    }),
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn recognize_builtin(
        image: &DynamicImage,
        language: Option<&str>,
        content_type: OcrContentType,
        tesseract_bin: &Path,
        models_dir: &Path,
        allows_geometry_changing_recovery: bool,
    ) -> MediaResult<OcrResult> {
        let (img_w, img_h) = image.dimensions();
        if img_w == 0 || img_h == 0 {
            return Err(MediaError::ImageConversion("empty image".to_string()));
        }

        let normalized_lang = normalize_language_identifier(language);
        let prefers_cjk = normalized_lang.as_deref().is_some_and(is_cjk_language);
        let tess_available = is_tesseract_available(tesseract_bin);
        let installed_langs = if tess_available {
            list_tesseract_langs(tesseract_bin)
        } else {
            Vec::new()
        };
        let tess_lang = resolve_tesseract_lang(normalized_lang.as_deref(), &installed_langs);

        let ocrs_lines = run_ocrs_if_models_present(image, models_dir).unwrap_or_default();

        if !tess_available && ocrs_lines.is_empty() {
            return Err(MediaError::OcrRecognitionFailed(
                "tesseract binary not found and no ocrs models available".to_string(),
            ));
        }

        let mut best_candidate: Option<(OcrResult, f32)> = None;
        let min_accept = if content_type == OcrContentType::Code {
            0.42
        } else {
            0.55
        };

        // Pass 1: primary PSM 6 (uniform block of text) and fallback PSM 3 (auto page seg)
        let primary_psms = if content_type == OcrContentType::DenseDocument {
            [3u8, 6u8]
        } else {
            [6u8, 3u8]
        };

        if tess_available {
            for psm in primary_psms {
                if let Ok(mut lines) = run_tesseract_tsv(image, tesseract_bin, &tess_lang, psm) {
                    merge_ocrs_lines(&mut lines, &ocrs_lines);
                    if !lines.is_empty() {
                        let result = build_ocr_result(
                            &format!("tesseract-psm{psm}"),
                            lines,
                            img_w as f64,
                            img_h as f64,
                            prefers_cjk,
                        );
                        let quality = score_ocr_result(&result, normalized_lang.as_deref());
                        if is_acceptable(&result, quality, min_accept, content_type) {
                            return Ok(result);
                        }
                        update_best(&mut best_candidate, result, quality);
                    }
                }
            }

            // Pass 2: contrast-enhanced recovery pass (same geometry, safe for layout!)
            let enhanced = make_contrast_enhanced_image(image);
            for psm in [6u8, 3u8] {
                if let Ok(mut lines) = run_tesseract_tsv(&enhanced, tesseract_bin, &tess_lang, psm)
                {
                    merge_ocrs_lines(&mut lines, &ocrs_lines);
                    if !lines.is_empty() {
                        let result = build_ocr_result(
                            &format!("tesseract-contrast-psm{psm}"),
                            lines,
                            img_w as f64,
                            img_h as f64,
                            prefers_cjk,
                        );
                        let quality = score_ocr_result(&result, normalized_lang.as_deref());
                        if is_acceptable(&result, quality, min_accept * 0.85, content_type) {
                            return Ok(result);
                        }
                        update_best(&mut best_candidate, result, quality);
                    }
                }
            }

            // Pass 3: vertical CJK normalization recovery pass
            if allows_geometry_changing_recovery
                && content_type != OcrContentType::Code
                && let Some(vertical_img) = VerticalCjkTextNormalizer::normalized_image(image)
            {
                let (vw, vh) = vertical_img.dimensions();
                for psm in [6u8, 7u8] {
                    if let Ok(lines) =
                        run_tesseract_tsv(&vertical_img, tesseract_bin, &tess_lang, psm)
                        && !lines.is_empty()
                    {
                        let result = build_ocr_result(
                            &format!("tesseract-vertical-cjk-psm{psm}"),
                            lines,
                            vw as f64,
                            vh as f64,
                            true,
                        );
                        let quality = score_ocr_result(&result, normalized_lang.as_deref());
                        if is_acceptable(&result, quality, 0.38, content_type) {
                            return Ok(result);
                        }
                        update_best(&mut best_candidate, result, quality);
                    }
                }
            }
        } else if !ocrs_lines.is_empty() {
            let result = build_ocr_result(
                "ocrs-builtin",
                ocrs_lines,
                img_w as f64,
                img_h as f64,
                prefers_cjk,
            );
            if meaningful_character_count(&result.text) > 0 {
                return Ok(result);
            }
        }

        if let Some((best, _)) = best_candidate
            && meaningful_character_count(&best.text) > 0
        {
            return Ok(best);
        }

        Err(MediaError::NoTextFound)
    }

    fn recognize_remote(
        image: &DynamicImage,
        content_type: OcrContentType,
        model: &CustomOcrModel,
        api_key: Option<&str>,
        timeout_secs: u64,
    ) -> MediaResult<OcrResult> {
        let endpoint =
            OpenAiEndpoint::endpoint_url(&model.base_url).ok_or(MediaError::InvalidBaseUrl)?;

        let scaled = resize_for_remote_ocr(image, REMOTE_OCR_MAX_DIM);
        let rgb = flatten_to_rgb_white(&scaled);
        let mut jpeg_bytes = Vec::new();
        {
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 90);
            encoder
                .encode_image(&rgb)
                .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        let prompt = model
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_remote_prompt(content_type));

        let payload = serde_json::json!({
            "model": model.model_identifier,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": prompt },
                    { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{b64}") } }
                ]
            }]
        });

        let content = OpenAiEndpoint::complete(&endpoint, api_key, &payload, timeout_secs)?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(MediaError::InvalidResponse(
                "empty remote OCR completion".to_string(),
            ));
        }

        let links = OcrLinkDetector::detect_web_links(trimmed, OcrLinkDetector::MAX_DETECTED_LINKS);
        Ok(OcrResult {
            engine: OcrEngine::Remote,
            profile_id: model.id.to_string(),
            text: trimmed.to_string(),
            blocks: Vec::new(),
            words: Vec::new(),
            lines: Vec::new(),
            links,
            qr_payloads: Vec::new(),
            confidence: 1.0,
        })
    }
}

pub(crate) struct OpenAiEndpoint;

impl OpenAiEndpoint {
    /// Normalizes a user-configured base URL into a `/chat/completions` URL.
    pub(crate) fn endpoint_url(base_url: &str) -> Option<String> {
        let mut normalized = base_url.trim().to_string();
        while normalized.ends_with('/') {
            normalized.pop();
        }
        if normalized.is_empty() {
            return None;
        }
        if !(normalized.starts_with("http://") || normalized.starts_with("https://")) {
            return None;
        }
        if normalized.ends_with("/chat/completions") {
            Some(normalized)
        } else if normalized.ends_with("/v1") {
            Some(format!("{normalized}/chat/completions"))
        } else {
            Some(format!("{normalized}/v1/chat/completions"))
        }
    }

    pub(crate) fn complete(
        endpoint: &str,
        api_key: Option<&str>,
        body: &serde_json::Value,
        timeout_secs: u64,
    ) -> MediaResult<String> {
        let agent = snapshotty_core::http::agent_builder()
            .timeout_read(Duration::from_secs(timeout_secs))
            .timeout_write(Duration::from_secs(timeout_secs))
            .timeout_connect(Duration::from_secs(15))
            .build();

        let mut req = agent.post(endpoint).set("Content-Type", "application/json");
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }

        let resp = match req.send_json(body.clone()) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(status, resp)) => {
                if status == 401 || status == 403 {
                    return Err(MediaError::Unauthorized);
                }
                let snippet = resp
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect::<String>()
                    .trim()
                    .to_string();
                return Err(MediaError::HttpStatus {
                    status,
                    body: snippet,
                });
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(MediaError::Unreachable(t.to_string()));
            }
        };

        let value: serde_json::Value = resp
            .into_json()
            .map_err(|e| MediaError::InvalidResponse(e.to_string()))?;
        extract_chat_completion_text(&value).ok_or_else(|| {
            MediaError::InvalidResponse("missing choices[0].message.content".to_string())
        })
    }
}

fn extract_chat_completion_text(value: &serde_json::Value) -> Option<String> {
    let content = value
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        let mut joined = String::new();
        for part in arr {
            if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                joined.push_str(text);
            }
        }
        return Some(joined);
    }
    None
}

fn default_remote_prompt(content_type: OcrContentType) -> &'static str {
    match content_type {
        OcrContentType::InterfaceText => {
            "Extract all text from this image exactly as it appears, preserving the original layout and line breaks. Output only the extracted text, with no commentary."
        }
        OcrContentType::DenseDocument => {
            "Transcribe all text in this document image, preserving paragraph structure and reading order. Output only the transcribed text, with no commentary."
        }
        OcrContentType::Code => {
            "Output only the raw code shown in this image, exactly as written, with no explanation and no markdown formatting."
        }
    }
}

fn resize_for_remote_ocr(image: &DynamicImage, max_dim: u32) -> DynamicImage {
    let (w, h) = image.dimensions();
    if w <= max_dim && h <= max_dim {
        return image.clone();
    }
    let scale = max_dim as f64 / w.max(h) as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    image.resize_exact(nw, nh, FilterType::Lanczos3)
}

pub(crate) fn flatten_to_rgb_white(image: &DynamicImage) -> image::RgbImage {
    let rgba = image.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let p = rgba.get_pixel(x, y);
            let a = p[3] as u32;
            if a == 255 {
                rgb.put_pixel(x, y, Rgb([p[0], p[1], p[2]]));
            } else if a == 0 {
                rgb.put_pixel(x, y, Rgb([255, 255, 255]));
            } else {
                let inv = 255 - a;
                let r = ((p[0] as u32 * a + 255 * inv) / 255) as u8;
                let g = ((p[1] as u32 * a + 255 * inv) / 255) as u8;
                let b = ((p[2] as u32 * a + 255 * inv) / 255) as u8;
                rgb.put_pixel(x, y, Rgb([r, g, b]));
            }
        }
    }
    rgb
}

fn make_contrast_enhanced_image(image: &DynamicImage) -> DynamicImage {
    let luma = image.to_luma8();
    let (w, h) = luma.dimensions();
    let mut enhanced = image::GrayImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let v = luma.get_pixel(x, y)[0] as f32 / 255.0;
            let adjusted = ((v - 0.5) * 1.32 + 0.5 + 0.02).clamp(0.0, 1.0);
            enhanced.put_pixel(x, y, Luma([(adjusted * 255.0).round() as u8]));
        }
    }
    // Mild unsharp luminance pass (0.45)
    let mut sharpened = enhanced.clone();
    if w >= 3 && h >= 3 {
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let center = enhanced.get_pixel(x, y)[0] as f32;
                let blur = (enhanced.get_pixel(x - 1, y)[0] as f32
                    + enhanced.get_pixel(x + 1, y)[0] as f32
                    + enhanced.get_pixel(x, y - 1)[0] as f32
                    + enhanced.get_pixel(x, y + 1)[0] as f32
                    + center * 4.0)
                    / 8.0;
                let out = (center + (center - blur) * 0.45).clamp(0.0, 255.0);
                sharpened.put_pixel(x, y, Luma([out.round() as u8]));
            }
        }
    }
    DynamicImage::ImageLuma8(sharpened)
}

fn is_tesseract_available(bin: &Path) -> bool {
    if bin.is_file() {
        return true;
    }
    Command::new(bin)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn list_tesseract_langs(bin: &Path) -> Vec<String> {
    let Ok(output) = Command::new(bin).arg("--list-langs").output() else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn normalize_language_identifier(language: Option<&str>) -> Option<String> {
    let raw = language?.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("zh-hant") || lower.starts_with("zh_tw") || lower.starts_with("zh-tw") {
        return Some("zh-Hant".to_string());
    }
    if lower.starts_with("zh") {
        return Some("zh-Hans".to_string());
    }
    let primary = lower.split(['-', '_']).next().unwrap_or(&lower);
    Some(primary.to_string())
}

fn resolve_tesseract_lang(normalized_lang: Option<&str>, installed: &[String]) -> String {
    let preferred = match normalized_lang {
        Some("vi") => vec!["vie", "eng"],
        Some("es") => vec!["spa", "eng"],
        Some("ru") => vec!["rus", "eng"],
        Some("fr") => vec!["fra", "eng"],
        Some("de") => vec!["deu", "eng"],
        Some("ja") => vec!["jpn", "eng"],
        Some("ko") => vec!["kor", "eng"],
        Some("zh-Hans") => vec!["chi_sim", "eng"],
        Some("zh-Hant") => vec!["chi_tra", "eng"],
        Some("ar") => vec!["ara", "eng"],
        Some("hi") => vec!["hin", "eng"],
        Some("it") => vec!["ita", "eng"],
        Some("pt") => vec!["por", "eng"],
        Some("nl") => vec!["nld", "eng"],
        Some("pl") => vec!["pol", "eng"],
        Some("th") => vec!["tha", "eng"],
        Some("tr") => vec!["tur", "eng"],
        Some("uk") => vec!["ukr", "eng"],
        _ => vec!["eng"],
    };

    if installed.is_empty() {
        return preferred[0].to_string();
    }

    let valid: Vec<&str> = preferred
        .into_iter()
        .filter(|code| installed.iter().any(|inst| inst == code))
        .collect();
    if valid.is_empty() {
        if installed.iter().any(|l| l == "eng") {
            "eng".to_string()
        } else {
            installed[0].clone()
        }
    } else {
        valid.join("+")
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn create(prefix: &str, suffix: &str) -> MediaResult<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}_{}{suffix}", Uuid::new_v4()));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) fn create_temp_file(prefix: &str, suffix: &str) -> MediaResult<(PathBuf, TempCleanup)> {
    let guard = TempFileGuard::create(prefix, suffix)?;
    let path = guard.path().to_path_buf();
    std::mem::forget(guard);
    Ok((path.clone(), TempCleanup(path)))
}

pub(crate) struct TempCleanup(PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_tesseract_tsv(
    image: &DynamicImage,
    tesseract_bin: &Path,
    lang: &str,
    psm: u8,
) -> MediaResult<Vec<OcrLine>> {
    let (tmp_path, _cleanup) = create_temp_file("snapshotty_ocr", ".png")?;

    let mut png_bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|e| MediaError::EncodingFailed(e.to_string()))?;
    std::fs::write(&tmp_path, &png_bytes)?;

    let output = Command::new(tesseract_bin)
        .arg(&tmp_path)
        .arg("stdout")
        .arg("--oem")
        .arg("1")
        .arg("--psm")
        .arg(psm.to_string())
        .arg("-l")
        .arg(lang)
        .arg("tsv")
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(MediaError::OcrRecognitionFailed(stderr));
    }

    let tsv = String::from_utf8_lossy(&output.stdout);
    Ok(parse_tesseract_tsv(&tsv))
}

pub(crate) fn parse_tesseract_tsv(tsv: &str) -> Vec<OcrLine> {
    let mut grouped: HashMap<(u32, u32, u32, u32), Vec<OcrWord>> = HashMap::new();
    let mut line_order: Vec<(u32, u32, u32, u32)> = Vec::new();

    for (idx, raw_line) in tsv.lines().enumerate() {
        if idx == 0 && raw_line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = raw_line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let Ok(level) = cols[0].trim().parse::<u8>() else {
            continue;
        };
        if level != 5 {
            continue;
        }
        let text = cols[11..].join("\t");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let page = cols[1].trim().parse::<u32>().unwrap_or(0);
        let block = cols[2].trim().parse::<u32>().unwrap_or(0);
        let par = cols[3].trim().parse::<u32>().unwrap_or(0);
        let line = cols[4].trim().parse::<u32>().unwrap_or(0);
        let left = cols[6].trim().parse::<f64>().unwrap_or(0.0);
        let top = cols[7].trim().parse::<f64>().unwrap_or(0.0);
        let width = cols[8].trim().parse::<f64>().unwrap_or(0.0);
        let height = cols[9].trim().parse::<f64>().unwrap_or(0.0);
        let conf_raw = cols[10].trim().parse::<f32>().unwrap_or(-1.0);
        if conf_raw < 0.0 || width <= 0.0 || height <= 0.0 {
            continue;
        }
        let confidence = (conf_raw / 100.0).clamp(0.0, 1.0);
        let key = (page, block, par, line);
        if !grouped.contains_key(&key) {
            line_order.push(key);
        }
        grouped.entry(key).or_default().push(OcrWord {
            text: trimmed.to_string(),
            bounds: Rect::new(left, top, width, height),
            confidence,
        });
    }

    let mut lines = Vec::new();
    for key in line_order {
        if let Some(mut words) = grouped.remove(&key) {
            if words.is_empty() {
                continue;
            }
            words.sort_by(|a, b| a.bounds.min_x().total_cmp(&b.bounds.min_x()));
            let text = words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let mut bounds = words[0].bounds;
            for w in words.iter().skip(1) {
                bounds = bounds.union(w.bounds);
            }
            let avg_conf = words.iter().map(|w| w.confidence).sum::<f32>() / words.len() as f32;
            lines.push(OcrLine {
                text,
                bounds,
                confidence: avg_conf,
                words,
            });
        }
    }

    sort_lines_reading_order(&mut lines);
    lines
}

fn run_ocrs_if_models_present(image: &DynamicImage, models_dir: &Path) -> Option<Vec<OcrLine>> {
    use ocrs::{ImageSource, OcrEngine as OcrsEngine, OcrEngineParams, TextItem};

    let det_path = ["text-detection.rten", "ocrs-detection.rten"]
        .iter()
        .map(|name| models_dir.join(name))
        .find(|p| p.is_file())?;
    let rec_path = ["text-recognition.rten", "ocrs-recognition.rten"]
        .iter()
        .map(|name| models_dir.join(name))
        .find(|p| p.is_file())?;

    let det_model = rten::Model::load_file(det_path).ok()?;
    let rec_model = rten::Model::load_file(rec_path).ok()?;
    let engine = OcrsEngine::new(OcrEngineParams {
        detection_model: Some(det_model),
        recognition_model: Some(rec_model),
        ..Default::default()
    })
    .ok()?;

    let rgb = image.to_rgb8();
    let src = ImageSource::from_bytes(rgb.as_raw(), rgb.dimensions()).ok()?;
    let input = engine.prepare_input(src).ok()?;
    let word_rects = engine.detect_words(&input).ok()?;
    let line_rects = engine.find_text_lines(&input, &word_rects);
    let recognized = engine.recognize_text(&input, &line_rects).ok()?;

    let mut lines = Vec::new();
    for line_opt in recognized.into_iter().flatten() {
        let text = line_opt.to_string();
        if text.trim().is_empty() {
            continue;
        }
        let r = line_opt.bounding_rect();
        let bounds = Rect::new(
            r.left() as f64,
            r.top() as f64,
            r.width() as f64,
            r.height() as f64,
        );
        let words: Vec<OcrWord> = line_opt
            .words()
            .filter_map(|w| {
                let wt = w.to_string();
                if wt.trim().is_empty() {
                    return None;
                }
                let wr = w.bounding_rect();
                Some(OcrWord {
                    text: wt,
                    bounds: Rect::new(
                        wr.left() as f64,
                        wr.top() as f64,
                        wr.width() as f64,
                        wr.height() as f64,
                    ),
                    confidence: 0.85,
                })
            })
            .collect();
        lines.push(OcrLine {
            text,
            bounds,
            confidence: 0.85,
            words,
        });
    }
    sort_lines_reading_order(&mut lines);
    Some(lines)
}

fn merge_ocrs_lines(primary: &mut Vec<OcrLine>, ocrs_lines: &[OcrLine]) {
    if ocrs_lines.is_empty() {
        return;
    }
    for candidate in ocrs_lines {
        let overlaps_existing = primary.iter().any(|existing| {
            if let Some(inter) = existing.bounds.intersection(candidate.bounds) {
                let min_area = existing
                    .bounds
                    .size()
                    .area()
                    .min(candidate.bounds.size().area())
                    .max(1.0);
                inter.size().area() / min_area >= 0.35
            } else {
                false
            }
        });
        if !overlaps_existing {
            primary.push(candidate.clone());
        }
    }
    sort_lines_reading_order(primary);
}

fn sort_lines_reading_order(lines: &mut [OcrLine]) {
    lines.sort_by(|lhs, rhs| {
        let vertical_delta = (lhs.bounds.center().y - rhs.bounds.center().y).abs();
        let row_tolerance = lhs.bounds.height.max(rhs.bounds.height) * 0.6;
        if vertical_delta > row_tolerance {
            lhs.bounds.min_y().total_cmp(&rhs.bounds.min_y())
        } else {
            lhs.bounds.min_x().total_cmp(&rhs.bounds.min_x())
        }
    });
}

fn build_ocr_result(
    profile_id: &str,
    lines: Vec<OcrLine>,
    img_w: f64,
    img_h: f64,
    prefers_cjk: bool,
) -> OcrResult {
    let formatter = OcrTextLayoutFormatter::new(img_w, img_h, prefers_cjk);
    let text = formatter.format_text(&lines);
    let blocks = formatter.blocks(&lines);
    let words: Vec<OcrWord> = lines.iter().flat_map(|l| l.words.iter().cloned()).collect();
    let confidence = if lines.is_empty() {
        0.0
    } else {
        lines.iter().map(|l| l.confidence).sum::<f32>() / lines.len() as f32
    };
    let links = OcrLinkDetector::detect_web_links(&text, OcrLinkDetector::MAX_DETECTED_LINKS);

    OcrResult {
        engine: OcrEngine::Builtin,
        profile_id: profile_id.to_string(),
        text,
        blocks,
        words,
        lines,
        links,
        qr_payloads: Vec::new(),
        confidence,
    }
}

fn update_best(best: &mut Option<(OcrResult, f32)>, candidate: OcrResult, score: f32) {
    match best {
        None => *best = Some((candidate, score)),
        Some((_, best_score)) if score > *best_score => *best = Some((candidate, score)),
        _ => {}
    }
}

fn is_acceptable(
    result: &OcrResult,
    quality_score: f32,
    min_accept: f32,
    content_type: OcrContentType,
) -> bool {
    let trimmed = result.text.trim();
    if trimmed.is_empty() || meaningful_character_count(trimmed) == 0 {
        return false;
    }
    if content_type == OcrContentType::Code {
        return result.confidence >= min_accept;
    }
    quality_score >= min_accept
}

fn score_ocr_result(result: &OcrResult, preferred_lang: Option<&str>) -> f32 {
    let trimmed = result.text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let meaningful = meaningful_character_count(trimmed);
    let cjk = cjk_character_count(trimmed);
    let line_count = result.lines.len().max(1) as f32;
    let avg_line_len = meaningful as f32 / line_count;
    let mut score = result.confidence;

    score += match meaningful {
        24.. => 0.18,
        12..=23 => 0.10,
        4..=11 => 0.04,
        _ => -0.06,
    };
    if avg_line_len >= 10.0 {
        score += 0.06;
    } else if avg_line_len < 1.5 {
        score -= 0.08;
    }
    if cjk > 0 {
        score += 0.05;
    }
    if let Some(lang) = preferred_lang
        && is_cjk_language(lang)
    {
        if cjk > 0 {
            score += 0.12;
        } else {
            score -= 0.10;
        }
    }
    score
}

fn is_cjk_language(lang: &str) -> bool {
    matches!(lang, "ja" | "ko" | "zh-Hans" | "zh-Hant")
}

fn is_cjk_char(c: char) -> bool {
    let v = c as u32;
    (0x3400..=0x4DBF).contains(&v)
        || (0x4E00..=0x9FFF).contains(&v)
        || (0xF900..=0xFAFF).contains(&v)
        || (0x3040..=0x309F).contains(&v)
        || (0x30A0..=0x30FF).contains(&v)
        || (0x1100..=0x11FF).contains(&v)
        || (0x3130..=0x318F).contains(&v)
        || (0xAC00..=0xD7AF).contains(&v)
}

fn meaningful_character_count(text: &str) -> usize {
    text.chars()
        .filter(|c| !c.is_whitespace() && (c.is_alphanumeric() || is_cjk_char(*c)))
        .count()
}

fn cjk_character_count(text: &str) -> usize {
    text.chars().filter(|c| is_cjk_char(*c)).count()
}

#[cfg(test)]
mod language_choice_tests {
    use super::*;

    fn all_packs() -> Vec<String> {
        [
            "eng", "jpn", "chi_sim", "chi_tra", "kor", "vie", "spa", "fra", "deu", "ita", "por",
            "nld", "pol", "rus", "ukr", "tur", "ara", "hin", "tha",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    /// Every language the Settings list offers reaches its own pack, not English.
    #[test]
    fn each_offered_language_selects_its_pack() {
        let expected = [
            ("ja", "jpn"),
            ("zh-Hans", "chi_sim"),
            ("zh-Hant", "chi_tra"),
            ("ko", "kor"),
            ("vi", "vie"),
            ("es", "spa"),
            ("fr", "fra"),
            ("de", "deu"),
            ("it", "ita"),
            ("pt", "por"),
            ("nl", "nld"),
            ("pl", "pol"),
            ("ru", "rus"),
            ("uk", "ukr"),
            ("tr", "tur"),
            ("ar", "ara"),
            ("hi", "hin"),
            ("th", "tha"),
        ];
        for (code, pack) in expected {
            let normalized = normalize_language_identifier(Some(code));
            let chosen = resolve_tesseract_lang(normalized.as_deref(), &all_packs());
            assert!(chosen.starts_with(pack), "{code} -> {chosen}");
        }
        assert_eq!(resolve_tesseract_lang(None, &all_packs()), "eng");
    }

    #[test]
    fn a_missing_pack_falls_back_to_english() {
        let only_english = vec!["eng".to_string()];
        assert_eq!(resolve_tesseract_lang(Some("ja"), &only_english), "eng");
    }
}
