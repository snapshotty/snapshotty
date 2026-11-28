use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::OnceLock;

use image::{DynamicImage, GenericImageView};
use regex::Regex;
use serde::{Deserialize, Serialize};
use snapshotty_core::{Rect, SnapshottyPaths};

use crate::ocr::{OcrLine, OcrWord};

/// Sensitive data categories detectable from OCR text and image content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SensitiveCategory {
    Emails,
    PhoneNumbers,
    Urls,
    PaymentCards,
    Credentials,
    Faces,
    People,
}

/// Detected redaction bounding box in top-left image pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RedactionRegion {
    pub rect: Rect,
    pub category: SensitiveCategory,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SensitiveTextMatch {
    pub category: SensitiveCategory,
    pub start: usize,
    pub end: usize,
    pub confidence: f32,
}

/// Deterministic sensitive-data detector over OCR text, word/line geometry,
/// and multi-line payment card layouts.
pub struct SensitiveDataDetector;

impl SensitiveDataDetector {
    /// Detects sensitive spans in plain text (byte offsets `[start, end)`).
    pub fn detect_text_matches(text: &str) -> Vec<SensitiveTextMatch> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut matches: Vec<SensitiveTextMatch> = Vec::new();

        // 1. Emails
        static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
        let email_re = EMAIL_RE.get_or_init(|| {
            Regex::new(r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b").expect("valid email regex")
        });
        for m in email_re.find_iter(text) {
            Self::append_unique(
                SensitiveTextMatch {
                    category: SensitiveCategory::Emails,
                    start: m.start(),
                    end: m.end(),
                    confidence: 0.94,
                },
                &mut matches,
            );
        }

        // 2. URLs
        static URL_RE: OnceLock<Regex> = OnceLock::new();
        let url_re = URL_RE.get_or_init(|| {
            Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s<>"'`)\]}]+"#).expect("valid url regex")
        });
        for m in url_re.find_iter(text) {
            let raw = m
                .as_str()
                .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            let end = m.start() + raw.len();
            if end > m.start() && !raw.contains('@') {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::Urls,
                        start: m.start(),
                        end,
                        confidence: 0.88,
                    },
                    &mut matches,
                );
            }
        }

        // 3. Access tokens (AWS, GitHub, Slack, Stripe, OpenAI, JWT, Bearer)
        static TOKEN_REGEXES: OnceLock<Vec<Regex>> = OnceLock::new();
        let token_res = TOKEN_REGEXES.get_or_init(|| {
            [
                r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
                r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b",
                r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
                r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
                r"\b(?:sk|pk)_(?:live|test)_[A-Za-z0-9]{16,}\b",
                r"\bsk-[A-Za-z0-9_-]{20,}\b",
                r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
            ]
            .iter()
            .map(|p| Regex::new(p).expect("valid token regex"))
            .collect()
        });
        for re in token_res {
            for m in re.find_iter(text) {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::Credentials,
                        start: m.start(),
                        end: m.end(),
                        confidence: 0.98,
                    },
                    &mut matches,
                );
            }
        }

        static BEARER_RE: OnceLock<Regex> = OnceLock::new();
        let bearer_re = BEARER_RE.get_or_init(|| {
            Regex::new(r"(?i)\bBearer\s+([A-Za-z0-9._~+/=-]{10,})").expect("valid bearer regex")
        });
        for caps in bearer_re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::Credentials,
                        start: m.start(),
                        end: m.end(),
                        confidence: 0.97,
                    },
                    &mut matches,
                );
            }
        }

        // 4. key=value credentials
        static CRED_RE: OnceLock<Regex> = OnceLock::new();
        let cred_re = CRED_RE.get_or_init(|| {
            Regex::new(
                r#"(?i)\b(?:api[_-]?key|api[_-]?secret|access[_-]?token|auth[_-]?token|password|passwd|secret|client[_-]?secret|private[_-]?key)\b\s*[:=]\s*["']?([A-Za-z0-9_./+=:-]{6,})"#,
            )
            .expect("valid credential regex")
        });
        for caps in cred_re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::Credentials,
                        start: m.start(),
                        end: m.end(),
                        confidence: 0.96,
                    },
                    &mut matches,
                );
            }
        }

        // 5. Payment cards (Luhn + plausible issuer prefix or grouped card)
        static CARD_RE: OnceLock<Regex> = OnceLock::new();
        let card_re = CARD_RE
            .get_or_init(|| Regex::new(r"\b(?:\d[ -]?){13,19}\b").expect("valid card regex"));
        for m in card_re.find_iter(text) {
            let candidate = m.as_str();
            let digits: String = candidate.chars().filter(|c| c.is_ascii_digit()).collect();
            if (13..=19).contains(&digits.len())
                && Self::has_plausible_payment_card_prefix(&digits)
                && (Self::passes_luhn(&digits) || Self::is_grouped_payment_card_number(candidate))
            {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::PaymentCards,
                        start: m.start(),
                        end: m.end(),
                        confidence: 0.98,
                    },
                    &mut matches,
                );
            }
        }

        // 6. Phone numbers
        static PHONE_RE: OnceLock<Regex> = OnceLock::new();
        let phone_re = PHONE_RE.get_or_init(|| {
            Regex::new(
                r"(?:\+\d{1,3}[\s.-]?)?(?:\(\d{2,4}\)|\b\d{2,4})[\s.-]\d{3,4}[\s.-]\d{3,4}\b|\+\d{1,3}[\s.-]?\d{6,12}\b",
            )
            .expect("valid phone regex")
        });
        for m in phone_re.find_iter(text) {
            let digit_count = m.as_str().chars().filter(|c| c.is_ascii_digit()).count();
            if (7..=15).contains(&digit_count) {
                Self::append_unique(
                    SensitiveTextMatch {
                        category: SensitiveCategory::PhoneNumbers,
                        start: m.start(),
                        end: m.end(),
                        confidence: 0.82,
                    },
                    &mut matches,
                );
            }
        }

        matches.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
        matches
    }

    /// Detects redaction regions in top-left image coordinates from OCR words and lines.
    pub fn detect_from_ocr(
        words: &[OcrWord],
        lines: &[OcrLine],
        categories: &[SensitiveCategory],
    ) -> Vec<RedactionRegion> {
        if categories.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<SensitiveCategory> = categories.iter().copied().collect();
        let effective_lines = if lines.is_empty() && !words.is_empty() {
            Self::synthesize_lines_from_words(words)
        } else {
            lines.to_vec()
        };
        if effective_lines.is_empty() {
            return Vec::new();
        }

        let image_bounds = Self::estimated_image_bounds(&effective_lines, words);
        let mut card_regions = Vec::new();
        let mut other_regions = Vec::new();

        if wanted.contains(&SensitiveCategory::PaymentCards) {
            for row in &Self::grouped_rows(&effective_lines) {
                card_regions.extend(Self::payment_card_number_regions(row, image_bounds));
            }
        }

        for line in &effective_lines {
            let matches = Self::detect_text_matches(&line.text);
            for m in matches {
                if !wanted.contains(&m.category) {
                    continue;
                }
                let match_rect = Self::rect_for_match(line, words, m.start, m.end);
                let padded = Self::padded_clamped_rect(match_rect, m.category, image_bounds);
                if padded.width > 0.0 && padded.height > 0.0 {
                    let region = RedactionRegion {
                        rect: padded,
                        category: m.category,
                    };
                    if m.category == SensitiveCategory::PaymentCards {
                        card_regions.push(region);
                    } else {
                        other_regions.push(region);
                    }
                }
            }
        }

        if wanted.contains(&SensitiveCategory::PaymentCards) && !card_regions.is_empty() {
            card_regions.extend(Self::payment_card_expiration_regions(
                &effective_lines,
                image_bounds,
            ));
            card_regions.extend(Self::payment_cardholder_regions(
                &effective_lines,
                &card_regions,
                image_bounds,
            ));
        }

        let mut regions = card_regions;
        regions.extend(other_regions);
        Self::merge_overlapping_regions(regions)
    }

    pub fn passes_luhn(digits: &str) -> bool {
        if digits.is_empty() {
            return false;
        }
        let mut sum = 0u32;
        let mut should_double = false;
        for ch in digits.chars().rev() {
            let Some(d) = ch.to_digit(10) else {
                return false;
            };
            let mut val = d;
            if should_double {
                val *= 2;
                if val > 9 {
                    val -= 9;
                }
            }
            sum += val;
            should_double = !should_double;
        }
        sum > 0 && sum.is_multiple_of(10)
    }

    pub fn has_plausible_payment_card_prefix(digits: &str) -> bool {
        if digits.len() < 2 {
            return false;
        }
        let p2: i32 = digits.get(..2).and_then(|s| s.parse().ok()).unwrap_or(-1);
        let p3: i32 = digits.get(..3).and_then(|s| s.parse().ok()).unwrap_or(-1);
        let p4: i32 = digits.get(..4).and_then(|s| s.parse().ok()).unwrap_or(-1);

        digits.starts_with('4')
            || (51..=55).contains(&p2)
            || p2 == 34
            || p2 == 37
            || (2221..=2720).contains(&p4)
            || digits.starts_with("6011")
            || digits.starts_with("65")
            || (644..=649).contains(&p3)
            || digits.starts_with("35")
            || matches!(p2, 30 | 36 | 38 | 39)
            || digits.starts_with("62")
    }

    pub fn is_grouped_payment_card_number(text: &str) -> bool {
        static GROUPED_RE: OnceLock<Regex> = OnceLock::new();
        let re = GROUPED_RE.get_or_init(|| {
            Regex::new(r"^\d{4}(?:[ -]\d{4}){2,4}$").expect("valid grouped card regex")
        });
        let trimmed = text.trim();
        let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
        re.is_match(trimmed) && Self::has_plausible_payment_card_prefix(&digits)
    }

    fn append_unique(candidate: SensitiveTextMatch, matches: &mut Vec<SensitiveTextMatch>) {
        if let Some(idx) = matches
            .iter()
            .position(|m| m.start < candidate.end && candidate.start < m.end)
        {
            let existing = &matches[idx];
            if candidate.confidence > existing.confidence
                || (candidate.end - candidate.start) > (existing.end - existing.start)
            {
                matches[idx] = candidate;
            }
            return;
        }
        matches.push(candidate);
    }

    fn synthesize_lines_from_words(words: &[OcrWord]) -> Vec<OcrLine> {
        let mut sorted = words.to_vec();
        sorted.sort_by(|a, b| {
            let dy = (a.bounds.center().y - b.bounds.center().y).abs();
            if dy < 0.5 {
                a.bounds.min_x().total_cmp(&b.bounds.min_x())
            } else {
                a.bounds.center().y.total_cmp(&b.bounds.center().y)
            }
        });

        let mut rows: Vec<Vec<OcrWord>> = Vec::new();
        for w in sorted {
            if let Some(row) = rows.iter_mut().find(|r| {
                let row_h = r.iter().map(|x| x.bounds.height).fold(0.0f64, f64::max);
                let row_cy = r.iter().map(|x| x.bounds.center().y).sum::<f64>() / r.len() as f64;
                (w.bounds.center().y - row_cy).abs() <= w.bounds.height.max(row_h) * 0.65
            }) {
                row.push(w);
            } else {
                rows.push(vec![w]);
            }
        }

        rows.into_iter()
            .map(|mut row| {
                row.sort_by(|a, b| a.bounds.min_x().total_cmp(&b.bounds.min_x()));
                let text = row
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut bounds = row[0].bounds;
                for w in row.iter().skip(1) {
                    bounds = bounds.union(w.bounds);
                }
                let confidence = row.iter().map(|w| w.confidence).sum::<f32>() / row.len() as f32;
                OcrLine {
                    text,
                    bounds,
                    confidence,
                    words: row,
                }
            })
            .collect()
    }

    fn estimated_image_bounds(lines: &[OcrLine], words: &[OcrWord]) -> Rect {
        let mut max_x = 1.0f64;
        let mut max_y = 1.0f64;
        for l in lines {
            max_x = max_x.max(l.bounds.max_x() + 16.0);
            max_y = max_y.max(l.bounds.max_y() + 16.0);
        }
        for w in words {
            max_x = max_x.max(w.bounds.max_x() + 16.0);
            max_y = max_y.max(w.bounds.max_y() + 16.0);
        }
        Rect::new(0.0, 0.0, max_x, max_y)
    }

    fn rect_for_match(line: &OcrLine, global_words: &[OcrWord], start: usize, end: usize) -> Rect {
        let full_len = line.text.len().max(1);
        let covered_ratio = (end.saturating_sub(start)) as f64 / full_len as f64;

        let candidate_words: Vec<&OcrWord> = if !line.words.is_empty() {
            line.words.iter().collect()
        } else {
            global_words
                .iter()
                .filter(|w| {
                    line.bounds
                        .inset(-4.0, -4.0)
                        .intersection(w.bounds)
                        .is_some()
                })
                .collect()
        };

        if !candidate_words.is_empty() {
            // Map word slices to character positions inside line.text
            let mut cursor = 0usize;
            let mut matched_rect: Option<Rect> = None;
            for w in &candidate_words {
                let wt = w.text.trim();
                if wt.is_empty() {
                    continue;
                }
                if let Some(rel) = line.text[cursor..].find(wt) {
                    let w_start = cursor + rel;
                    let w_end = w_start + wt.len();
                    cursor = w_end;
                    if w_start < end && start < w_end {
                        matched_rect = Some(match matched_rect {
                            None => w.bounds,
                            Some(acc) => acc.union(w.bounds),
                        });
                    }
                }
            }
            if let Some(r) = matched_rect {
                return if covered_ratio >= 0.6 {
                    r.union(line.bounds)
                } else {
                    r
                };
            }
        }

        if covered_ratio >= 0.6 {
            return line.bounds;
        }

        // Proportional horizontal fallback within line.bounds
        let x0 = line.bounds.min_x() + (start as f64 / full_len as f64) * line.bounds.width;
        let x1 = line.bounds.min_x() + (end as f64 / full_len as f64) * line.bounds.width;
        Rect::new(
            x0,
            line.bounds.min_y(),
            (x1 - x0).max(4.0),
            line.bounds.height,
        )
    }

    fn grouped_rows(lines: &[OcrLine]) -> Vec<Vec<OcrLine>> {
        let mut sorted = lines.to_vec();
        sorted.sort_by(|a, b| {
            let dy = (a.bounds.center().y - b.bounds.center().y).abs();
            if dy < 0.5 {
                a.bounds.min_x().total_cmp(&b.bounds.min_x())
            } else {
                a.bounds.center().y.total_cmp(&b.bounds.center().y)
            }
        });
        let mut rows: Vec<Vec<OcrLine>> = Vec::new();
        for line in sorted {
            if let Some(row) = rows.iter_mut().find(|r| {
                let rb = Self::row_bounds(r);
                let tol = line.bounds.height.max(rb.height) * 0.85;
                (line.bounds.center().y - rb.center().y).abs() <= tol
            }) {
                row.push(line);
            } else {
                rows.push(vec![line]);
            }
        }
        for row in &mut rows {
            row.sort_by(|a, b| a.bounds.min_x().total_cmp(&b.bounds.min_x()));
        }
        rows
    }

    fn payment_card_number_regions(row: &[OcrLine], image_bounds: Rect) -> Vec<RedactionRegion> {
        let mut regions = Vec::new();
        let mut seq: Vec<&OcrLine> = Vec::new();

        let flush = |seq: &mut Vec<&OcrLine>, regions: &mut Vec<RedactionRegion>| {
            if seq.is_empty() {
                return;
            }
            let combined = seq
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let digits: String = combined.chars().filter(|c| c.is_ascii_digit()).collect();
            if (13..=19).contains(&digits.len())
                && Self::has_plausible_payment_card_prefix(&digits)
                && (Self::passes_luhn(&digits) || Self::is_grouped_payment_card_number(&combined))
            {
                let mut bounds = seq[0].bounds;
                for l in seq.iter().skip(1) {
                    bounds = bounds.union(l.bounds);
                }
                let padded = Self::padded_clamped_rect(
                    bounds,
                    SensitiveCategory::PaymentCards,
                    image_bounds,
                );
                if padded.width > 0.0 && padded.height > 0.0 {
                    regions.push(RedactionRegion {
                        rect: padded,
                        category: SensitiveCategory::PaymentCards,
                    });
                }
            }
            seq.clear();
        };

        for line in row {
            if Self::is_payment_card_number_fragment(&line.text) {
                seq.push(line);
            } else {
                flush(&mut seq, &mut regions);
            }
        }
        flush(&mut seq, &mut regions);
        regions
    }

    fn payment_card_expiration_regions(
        lines: &[OcrLine],
        image_bounds: Rect,
    ) -> Vec<RedactionRegion> {
        let labels: Vec<&OcrLine> = lines
            .iter()
            .filter(|l| Self::is_expiration_label(&l.text))
            .collect();
        if labels.is_empty() {
            return Vec::new();
        }
        lines
            .iter()
            .filter(|l| {
                Self::is_payment_card_expiration_value(&l.text)
                    && labels
                        .iter()
                        .any(|lbl| Self::is_nearby_expiration_label(lbl, l))
            })
            .map(|l| RedactionRegion {
                rect: Self::padded_clamped_rect(
                    l.bounds,
                    SensitiveCategory::Credentials,
                    image_bounds,
                ),
                category: SensitiveCategory::PaymentCards,
            })
            .collect()
    }

    fn payment_cardholder_regions(
        lines: &[OcrLine],
        card_regions: &[RedactionRegion],
        image_bounds: Rect,
    ) -> Vec<RedactionRegion> {
        let lowest_card_y = card_regions
            .iter()
            .map(|r| r.rect.max_y())
            .fold(f64::MIN, f64::max);
        let card_min_x = card_regions
            .iter()
            .map(|r| r.rect.min_x())
            .fold(f64::MAX, f64::min);
        let left_tol = (image_bounds.width * 0.12).max(48.0);

        lines
            .iter()
            .filter(|l| {
                let norm = Self::normalized_words(&l.text);
                l.bounds.center().y > lowest_card_y
                    && (l.bounds.min_x() - card_min_x).abs() <= left_tol
                    && (Self::contains_cardholder_keyword(&norm)
                        || Self::looks_like_cardholder_name(&norm))
            })
            .map(|l| RedactionRegion {
                rect: Self::padded_clamped_rect(
                    l.bounds,
                    SensitiveCategory::Credentials,
                    image_bounds,
                ),
                category: SensitiveCategory::PaymentCards,
            })
            .collect()
    }

    fn is_payment_card_number_fragment(text: &str) -> bool {
        let trimmed = text.trim();
        let digits = trimmed.chars().filter(|c| c.is_ascii_digit()).count();
        digits >= 4
            && trimmed
                .chars()
                .all(|c| c.is_ascii_digit() || c == ' ' || c == '-')
    }

    fn is_payment_card_expiration_value(text: &str) -> bool {
        static EXP_RE: OnceLock<Regex> = OnceLock::new();
        let re = EXP_RE.get_or_init(|| {
            Regex::new(r"^(?:0[0-9]|1[0-2]|[0-9]{2})[/-](?:[0-9]{2}|[0-9]{4})$")
                .expect("valid expiry regex")
        });
        re.is_match(text.trim())
    }

    fn is_expiration_label(text: &str) -> bool {
        let norm = Self::normalized_words(text);
        norm.contains("VALID")
            || norm.contains("THRU")
            || norm.contains("EXP")
            || norm.contains("EXPIRES")
            || norm.contains("EXPIRY")
    }

    fn is_nearby_expiration_label(label: &OcrLine, value: &OcrLine) -> bool {
        let vert_tol = label.bounds.height.max(value.bounds.height) * 2.4;
        let same_band = (label.bounds.center().y - value.bounds.center().y).abs() <= vert_tol;
        let horiz_near = value.bounds.min_x() >= label.bounds.min_x()
            && (value.bounds.min_x() - label.bounds.max_x())
                <= (value.bounds.width * 1.4).max(64.0);
        same_band && horiz_near
    }

    fn contains_cardholder_keyword(norm: &str) -> bool {
        norm.contains("CARDHOLDER") || norm.contains("CARD HOLDER")
    }

    fn looks_like_cardholder_name(norm: &str) -> bool {
        const EXCLUDED: &[&str] = &["BANK", "VALID", "THRU", "MEMBER", "SINCE", "CARD", "NAME"];
        let tokens: Vec<&str> = norm.split_whitespace().filter(|t| !t.is_empty()).collect();
        (2..=4).contains(&tokens.len())
            && tokens.iter().all(|t| {
                t.chars().count() >= 2
                    && t.chars().all(|c| c.is_alphabetic())
                    && !EXCLUDED.contains(t)
            })
    }

    fn normalized_words(text: &str) -> String {
        text.to_uppercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn row_bounds(lines: &[OcrLine]) -> Rect {
        let mut acc = lines.first().map(|l| l.bounds).unwrap_or(Rect::ZERO);
        for l in lines.iter().skip(1) {
            acc = acc.union(l.bounds);
        }
        acc
    }

    fn padded_clamped_rect(rect: Rect, category: SensitiveCategory, image_bounds: Rect) -> Rect {
        let padded = if category == SensitiveCategory::PaymentCards {
            let hx = (rect.width * 0.06).clamp(8.0, 18.0);
            let vy = (rect.height * 0.85).clamp(8.0, 18.0);
            rect.inset(-hx, -vy)
        } else {
            let pad = (rect.width.max(rect.height) * 0.18).clamp(4.0, 12.0);
            rect.inset(-pad, -pad)
        };
        padded
            .standardized()
            .intersection(image_bounds)
            .unwrap_or(Rect::ZERO)
    }

    fn merge_overlapping_regions(regions: Vec<RedactionRegion>) -> Vec<RedactionRegion> {
        let mut merged: Vec<RedactionRegion> = Vec::new();
        for region in regions {
            if let Some(existing) = merged.iter_mut().find(|m| {
                m.category == region.category
                    && m.rect.inset(-2.0, -4.0).intersection(region.rect).is_some()
            }) {
                existing.rect = existing.rect.union(region.rect).standardized();
            } else {
                merged.push(region);
            }
        }
        merged
    }
}

/// Visual redaction detector for faces and people in top-left image coordinates.
pub struct VisualRedactionDetector;

impl VisualRedactionDetector {
    /// Detects faces and/or people using `rten` models if present in `models_dir`,
    /// otherwise using a deterministic multi-scale skin/chroma + contour/aspect
    /// head-and-torso detector.
    pub fn detect_visual(
        image: &DynamicImage,
        targets: &[SensitiveCategory],
        models_dir: Option<&Path>,
    ) -> Vec<RedactionRegion> {
        let want_faces = targets.contains(&SensitiveCategory::Faces);
        let want_people = targets.contains(&SensitiveCategory::People);
        if !want_faces && !want_people {
            return Vec::new();
        }

        let (orig_w, orig_h) = image.dimensions();
        if orig_w < 8 || orig_h < 8 {
            return Vec::new();
        }

        let resolved_models_dir = models_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| SnapshottyPaths::resolve().models_dir());

        let mut regions = Vec::new();
        let face_model_path = resolved_models_dir.join("face_detector.rten");
        let person_model_path = resolved_models_dir.join("person_detector.rten");

        let mut detected_faces: Option<Vec<Rect>> = None;
        if want_faces && face_model_path.is_file() {
            detected_faces = Self::run_rten_box_detector(image, &face_model_path);
        }
        let mut detected_people: Option<Vec<Rect>> = None;
        if want_people && person_model_path.is_file() {
            detected_people = Self::run_rten_box_detector(image, &person_model_path);
        }

        let heuristic_faces =
            if detected_faces.is_none() || (want_people && detected_people.is_none()) {
                Self::detect_skin_head_candidates(image)
            } else {
                Vec::new()
            };

        let image_bounds = Rect::new(0.0, 0.0, orig_w as f64, orig_h as f64);

        if want_faces {
            let raw_faces = detected_faces.unwrap_or_else(|| heuristic_faces.clone());
            for rect in raw_faces {
                // Brow-room padding in top-left coordinates ("above" decreases y)
                let horizontal = rect.width * 0.2;
                let above = rect.height * 0.45;
                let below = rect.height * 0.15;
                let padded = Rect::new(
                    rect.x - horizontal,
                    rect.y - above,
                    rect.width + horizontal * 2.0,
                    rect.height + above + below,
                );
                if let Some(clamped) = padded.standardized().intersection(image_bounds)
                    && clamped.width >= 2.0
                    && clamped.height >= 2.0
                {
                    regions.push(RedactionRegion {
                        rect: clamped,
                        category: SensitiveCategory::Faces,
                    });
                }
            }
        }

        if want_people {
            let raw_people = detected_people
                .unwrap_or_else(|| Self::infer_person_boxes_from_heads(image, &heuristic_faces));
            for rect in raw_people {
                let dx = (rect.width * 0.06).max(4.0);
                let dy = (rect.height * 0.04).max(4.0);
                let padded = rect.inset(-dx, -dy);
                if let Some(clamped) = padded.standardized().intersection(image_bounds)
                    && clamped.width >= 2.0
                    && clamped.height >= 2.0
                {
                    regions.push(RedactionRegion {
                        rect: clamped,
                        category: SensitiveCategory::People,
                    });
                }
            }
        }

        regions.sort_by(|a, b| {
            if (a.rect.min_y() - b.rect.min_y()).abs() > 0.5 {
                a.rect.min_y().total_cmp(&b.rect.min_y())
            } else {
                a.rect.min_x().total_cmp(&b.rect.min_x())
            }
        });
        regions
    }

    fn run_rten_box_detector(image: &DynamicImage, model_path: &Path) -> Option<Vec<Rect>> {
        use rten::Dimension;
        use rten_tensor::NdTensor;
        use rten_tensor::prelude::*;

        let model = rten::Model::load_file(model_path).ok()?;
        let (orig_w, orig_h) = image.dimensions();
        let (in_h, in_w) = match model.input_shape(0) {
            Some(shape) if shape.len() == 4 => (
                match shape[2] {
                    Dimension::Fixed(v) if v > 0 => v,
                    _ => 320,
                },
                match shape[3] {
                    Dimension::Fixed(v) if v > 0 => v,
                    _ => 320,
                },
            ),
            _ => (320, 320),
        };
        let resized = image.resize_exact(
            in_w as u32,
            in_h as u32,
            image::imageops::FilterType::Triangle,
        );
        let rgb = resized.to_rgb8();
        let plane_len = in_h * in_w;
        let mut data = vec![0.0f32; 3 * plane_len];
        for y in 0..in_h {
            for x in 0..in_w {
                let p = rgb.get_pixel(x as u32, y as u32);
                let idx = y * in_w + x;
                data[idx] = p[0] as f32 / 255.0;
                data[plane_len + idx] = p[1] as f32 / 255.0;
                data[2 * plane_len + idx] = p[2] as f32 / 255.0;
            }
        }
        let input = NdTensor::from_data([1, 3, in_h, in_w], data);
        let output = model.run_one(input.view().into(), None).ok()?;
        let tensor = output.into_tensor::<f32>()?;
        let shape = tensor.shape();
        let raw = tensor.data()?;
        let mut boxes = Vec::new();

        // Expect [N, 5] or [1, N, 5/6] with (x1, y1, x2, y2, score, ...)
        let cols = *shape.last()?;
        if cols < 5 {
            return None;
        }
        for chunk in raw.chunks_exact(cols) {
            let score = chunk[4];
            if score < 0.45 {
                continue;
            }
            let (mut x1, mut y1, mut x2, mut y2) = (chunk[0], chunk[1], chunk[2], chunk[3]);
            if x2 <= 1.5 && y2 <= 1.5 {
                x1 *= orig_w as f32;
                x2 *= orig_w as f32;
                y1 *= orig_h as f32;
                y2 *= orig_h as f32;
            } else {
                let sx = orig_w as f32 / in_w as f32;
                let sy = orig_h as f32 / in_h as f32;
                x1 *= sx;
                x2 *= sx;
                y1 *= sy;
                y2 *= sy;
            }
            let w = (x2 - x1) as f64;
            let h = (y2 - y1) as f64;
            if w >= 8.0 && h >= 8.0 {
                boxes.push(Rect::new(x1 as f64, y1 as f64, w, h));
            }
        }
        Some(boxes)
    }

    fn detect_skin_head_candidates(image: &DynamicImage) -> Vec<Rect> {
        let (orig_w, orig_h) = image.dimensions();
        let work_scale = if orig_w.max(orig_h) > 320 {
            320.0 / orig_w.max(orig_h) as f64
        } else {
            1.0
        };
        let work_w = ((orig_w as f64 * work_scale).round() as u32).max(1);
        let work_h = ((orig_h as f64 * work_scale).round() as u32).max(1);
        let small = if work_scale < 1.0 {
            image.resize_exact(work_w, work_h, image::imageops::FilterType::Triangle)
        } else {
            image.clone()
        };
        let rgb = small.to_rgb8();
        let len = (work_w * work_h) as usize;
        let mut mask = vec![false; len];

        for y in 0..work_h {
            for x in 0..work_w {
                let p = rgb.get_pixel(x, y);
                if is_skin_rgb(p[0], p[1], p[2]) {
                    mask[(y * work_w + x) as usize] = true;
                }
            }
        }

        // Morphological 3x3 closing (dilate then erode) to bridge eyes/mouth gaps
        let dilated = morph_dilate(&mask, work_w, work_h);
        let closed = morph_erode(&dilated, work_w, work_h);

        let min_area = ((work_w * work_h) as f64 * 0.0012).max(36.0) as usize;
        let mut visited = vec![false; len];
        let mut candidates = Vec::new();
        let inv_scale = 1.0 / work_scale;

        for sy in 0..work_h {
            for sx in 0..work_w {
                let start = (sy * work_w + sx) as usize;
                if !closed[start] || visited[start] {
                    continue;
                }
                let mut queue = VecDeque::new();
                queue.push_back((sx, sy));
                visited[start] = true;

                let (mut min_x, mut min_y, mut max_x, mut max_y) = (sx, sy, sx, sy);
                let mut count = 0usize;

                while let Some((cx, cy)) = queue.pop_front() {
                    count += 1;
                    min_x = min_x.min(cx);
                    min_y = min_y.min(cy);
                    max_x = max_x.max(cx);
                    max_y = max_y.max(cy);

                    for (nx, ny, ok) in [
                        (cx.wrapping_sub(1), cy, cx > 0),
                        (cx + 1, cy, cx + 1 < work_w),
                        (cx, cy.wrapping_sub(1), cy > 0),
                        (cx, cy + 1, cy + 1 < work_h),
                    ] {
                        if !ok {
                            continue;
                        }
                        let nidx = (ny * work_w + nx) as usize;
                        if closed[nidx] && !visited[nidx] {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }

                if count < min_area {
                    continue;
                }
                let bw = (max_x - min_x + 1) as f64;
                let bh = (max_y - min_y + 1) as f64;
                let aspect = bw / bh;
                let fill_ratio = count as f64 / (bw * bh);

                let mut luma_sum = 0.0f64;
                let mut luma_sq_sum = 0.0f64;
                let mut bbox_count = 0usize;
                for by in min_y..=max_y {
                    for bx in min_x..=max_x {
                        let p = rgb.get_pixel(bx, by);
                        let lum = 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
                        luma_sum += lum;
                        luma_sq_sum += lum * lum;
                        bbox_count += 1;
                    }
                }
                let mean_lum = luma_sum / bbox_count.max(1) as f64;
                let std_lum = ((luma_sq_sum / bbox_count.max(1) as f64) - mean_lum * mean_lum)
                    .max(0.0)
                    .sqrt();

                // Head-like proportions + natural facial feature contrast (rejects flat solids)
                if (0.45..=1.55).contains(&aspect)
                    && fill_ratio >= 0.35
                    && std_lum >= 4.0
                    && bw * inv_scale >= 12.0
                    && bh * inv_scale >= 12.0
                {
                    candidates.push(Rect::new(
                        min_x as f64 * inv_scale,
                        min_y as f64 * inv_scale,
                        bw * inv_scale,
                        bh * inv_scale,
                    ));
                }
            }
        }
        candidates
    }

    fn infer_person_boxes_from_heads(image: &DynamicImage, heads: &[Rect]) -> Vec<Rect> {
        let (img_w, img_h) = image.dimensions();
        let bounds = Rect::new(0.0, 0.0, img_w as f64, img_h as f64);
        heads
            .iter()
            .filter_map(|head| {
                let torso_w = head.width * 2.2;
                let torso_h = head.height * 4.5;
                let x = head.center().x - torso_w * 0.5;
                let y = head.y - head.height * 0.35;
                Rect::new(x, y, torso_w, torso_h).intersection(bounds)
            })
            .collect()
    }
}

#[inline]
fn is_skin_rgb(r: u8, g: u8, b: u8) -> bool {
    let rf = r as f32;
    let gf = g as f32;
    let bf = b as f32;
    // Standard RGB + YCbCr skin-tone locus
    if !(r > 95 && g > 40 && b > 20 && r > g && r > b && (r as i16 - g as i16).abs() > 15) {
        return false;
    }
    let y = 0.299 * rf + 0.587 * gf + 0.114 * bf;
    let cb = 128.0 - 0.168736 * rf - 0.331264 * gf + 0.5 * bf;
    let cr = 128.0 + 0.5 * rf - 0.418688 * gf - 0.081312 * bf;
    y > 50.0 && (77.0..=127.0).contains(&cb) && (133.0..=173.0).contains(&cr)
}

fn morph_dilate(mask: &[bool], w: u32, h: u32) -> Vec<bool> {
    let mut out = vec![false; mask.len()];
    for y in 0..h {
        for x in 0..w {
            let mut hit = false;
            'nbr: for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx >= 0
                        && nx < w as i32
                        && ny >= 0
                        && ny < h as i32
                        && mask[(ny as usize) * (w as usize) + (nx as usize)]
                    {
                        hit = true;
                        break 'nbr;
                    }
                }
            }
            out[(y * w + x) as usize] = hit;
        }
    }
    out
}

fn morph_erode(mask: &[bool], w: u32, h: u32) -> Vec<bool> {
    let mut out = vec![false; mask.len()];
    for y in 0..h {
        for x in 0..w {
            let mut all = true;
            'nbr: for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0
                        || nx >= w as i32
                        || ny < 0
                        || ny >= h as i32
                        || !mask[(ny as usize) * (w as usize) + (nx as usize)]
                    {
                        all = false;
                        break 'nbr;
                    }
                }
            }
            out[(y * w + x) as usize] = all;
        }
    }
    out
}
