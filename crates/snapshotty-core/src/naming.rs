use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureKind {
    Screenshot,
    Recording,
    Gif,
}

impl CaptureKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Recording => "recording",
            Self::Gif => "gif",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureNamingContext {
    pub kind: Option<CaptureKind>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    pub timestamp: Option<DateTime<Local>>,
}

pub struct CaptureOutputNaming;

impl CaptureOutputNaming {
    pub const DEFAULT_SCREENSHOT_TEMPLATE: &'static str = "Snapshotty_{datetime}_{ms}";
    pub const DEFAULT_RECORDING_TEMPLATE: &'static str = "Snapshotty_Recording_{datetime}";

    pub fn default_template(kind: CaptureKind) -> &'static str {
        match kind {
            CaptureKind::Screenshot => Self::DEFAULT_SCREENSHOT_TEMPLATE,
            CaptureKind::Recording | CaptureKind::Gif => Self::DEFAULT_RECORDING_TEMPLATE,
        }
    }

    pub fn token_values(ctx: &CaptureNamingContext) -> HashMap<&'static str, String> {
        let now = ctx.timestamp.unwrap_or_else(Local::now);
        let datetime = now.format("%Y-%m-%d_%H-%M-%S").to_string();
        let date = now.format("%Y-%m-%d").to_string();
        let year = now.format("%Y").to_string();
        let year_short = now.format("%y").to_string();
        let month = now.format("%m").to_string();
        let month_name = now.format("%B").to_string();
        let month_short = now.format("%b").to_string();
        let day = now.format("%d").to_string();
        let time = now.format("%H-%M-%S").to_string();
        let ms = format!("{:03}", now.timestamp_subsec_millis());
        let ts = now.timestamp().to_string();
        let kind_str = ctx
            .kind
            .map(CaptureKind::label)
            .unwrap_or("screenshot")
            .to_string();

        let app_name = Self::sanitize_component(ctx.app_name.as_deref().unwrap_or(""));
        let raw_title = ctx
            .window_title
            .as_deref()
            .unwrap_or("")
            .replace('/', "-")
            .chars()
            .take(80)
            .collect::<String>();
        let window_title = Self::sanitize_component(&raw_title);

        let mut map = HashMap::new();
        map.insert("datetime", datetime);
        map.insert("date", date);
        map.insert("year", year);
        map.insert("yearShort", year_short.clone());
        map.insert("year_short", year_short.clone());
        map.insert("yy", year_short);
        map.insert("month", month);
        map.insert("monthName", month_name.clone());
        map.insert("month_name", month_name);
        map.insert("monthShort", month_short.clone());
        map.insert("month_short", month_short);
        map.insert("day", day);
        map.insert("time", time);
        map.insert("ms", ms.clone());
        map.insert("SSS", ms);
        map.insert("timestamp", ts);
        map.insert("type", kind_str);
        map.insert("appName", app_name.clone());
        map.insert("app_name", app_name);
        map.insert("windowTitle", window_title.clone());
        map.insert("window.title", window_title);
        map
    }

    /// Resolves a template into a safe relative path (`subfolder/.../stem`) without extension.
    pub fn render_relative_stem(template: &str, ctx: &CaptureNamingContext) -> PathBuf {
        let effective = if template.trim().is_empty() {
            Self::default_template(ctx.kind.unwrap_or(CaptureKind::Screenshot))
        } else {
            template
        };
        let values = Self::token_values(ctx);
        let mut rendered = effective.to_string();
        for (token, val) in &values {
            let needle = format!("{{{token}}}");
            rendered = rendered.replace(&needle, val);
        }

        // Strip known media extensions embedded in templates.
        for ext in [
            ".png", ".jpg", ".jpeg", ".webp", ".heic", ".avif", ".mp4", ".mov", ".gif",
        ] {
            if rendered.to_ascii_lowercase().ends_with(ext) {
                let cut = rendered.len() - ext.len();
                rendered.truncate(cut);
                break;
            }
        }

        let mut segments: Vec<String> = rendered
            .split(['/', '\\'])
            .filter_map(|seg| {
                let trimmed = seg.trim();
                if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
                    return None;
                }
                let cleaned = Self::sanitize_component(trimmed);
                let cleaned =
                    cleaned.trim_matches(|c: char| c == '_' || c == '-' || c.is_whitespace());
                if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned.to_string())
                }
            })
            .collect();

        if segments.is_empty() {
            let fallback = Self::default_template(ctx.kind.unwrap_or(CaptureKind::Screenshot));
            return Self::render_relative_stem(fallback, ctx);
        }

        let last = segments.pop().unwrap_or_else(|| "Snapshotty".to_string());
        let mut out = PathBuf::new();
        for dir in segments {
            out.push(dir);
        }
        out.push(last);
        out
    }

    pub fn make_unique_file_path(base_dir: &Path, relative_stem: &Path, ext: &str) -> PathBuf {
        let clean_ext = ext.trim_start_matches('.');
        let parent = relative_stem
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| base_dir.join(p))
            .unwrap_or_else(|| base_dir.to_path_buf());
        let stem = relative_stem
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Snapshotty");

        let candidate = parent.join(format!("{stem}.{clean_ext}"));
        if !candidate.exists() {
            return candidate;
        }
        let ms_tag = format!("{:03}", Local::now().timestamp_subsec_millis());
        let ms_candidate = parent.join(format!("{stem}-{ms_tag}.{clean_ext}"));
        if !ms_candidate.exists() {
            return ms_candidate;
        }
        for idx in 2..=10_000 {
            let next = parent.join(format!("{stem}_{idx}.{clean_ext}"));
            if !next.exists() {
                return next;
            }
        }
        parent.join(format!("{stem}_{}.{clean_ext}", uuid::Uuid::new_v4()))
    }

    pub fn sanitize_component(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last_was_sep = false;
        for c in input.chars() {
            match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => {
                    if !last_was_sep {
                        out.push('-');
                        last_was_sep = true;
                    }
                }
                c if c.is_control() => {
                    if !last_was_sep {
                        out.push('_');
                        last_was_sep = true;
                    }
                }
                '_' => {
                    if !last_was_sep {
                        out.push('_');
                        last_was_sep = true;
                    }
                }
                c => {
                    out.push(c);
                    last_was_sep = false;
                }
            }
        }
        out.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn template_resolves_subfolders_strips_traversal_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let ts = Local.with_ymd_and_hms(2026, 11, 26, 14, 30, 5).unwrap();
        let ctx = CaptureNamingContext {
            kind: Some(CaptureKind::Screenshot),
            app_name: Some("Firefox".into()),
            window_title: Some("Docs / Guide".into()),
            timestamp: Some(ts),
        };
        let stem = CaptureOutputNaming::render_relative_stem(
            "../{appName}/{year}/{windowTitle}_{time}.png",
            &ctx,
        );
        assert_eq!(stem, PathBuf::from("Firefox/2026/Docs - Guide_14-30-05"));

        let p1 = CaptureOutputNaming::make_unique_file_path(dir.path(), &stem, "png");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, b"x").unwrap();
        let p2 = CaptureOutputNaming::make_unique_file_path(dir.path(), &stem, "png");
        assert_ne!(p2, p1);
        assert!(p2.extension().and_then(|e| e.to_str()) == Some("png"));
    }
}
