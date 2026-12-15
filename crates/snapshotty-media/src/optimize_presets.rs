//! The named "optimize" presets shared by Quick Access (the Optimize menu), automations (the
//! Convert step's `optimize_preset`) and Settings. A preset is referred to by its key, a short
//! name such as `web`, never by an opaque id, so a recipe or `config.toml` stays readable.

use crate::image_io::{QuickAccessOptimizeFormat, QuickAccessOptimizeSettings};

/// A named combination of format, quality and size limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptimizePreset {
    /// Stable name used in automations and settings, lowercase with dashes.
    pub key: &'static str,
    /// Name shown in menus.
    pub label: &'static str,
    pub format: QuickAccessOptimizeFormat,
    pub quality_percent: u32,
    /// Largest result in kilobytes (1 KB = 1024 bytes), if the preset has a limit.
    pub max_file_kb: Option<u32>,
}

impl OptimizePreset {
    pub fn settings(&self) -> QuickAccessOptimizeSettings {
        QuickAccessOptimizeSettings {
            scale_percent: 100,
            format: self.format,
            quality_percent: self.quality_percent,
            max_file_size: self.max_file_kb.map(|kb| kb as usize * 1024),
        }
    }
}

pub const OPTIMIZE_PRESETS: [OptimizePreset; 5] = [
    OptimizePreset {
        key: "web",
        label: "Web (WebP, 80%)",
        format: QuickAccessOptimizeFormat::Webp,
        quality_percent: 80,
        max_file_kb: None,
    },
    OptimizePreset {
        key: "small-jpeg",
        label: "Small (JPEG, 70%)",
        format: QuickAccessOptimizeFormat::Jpeg,
        quality_percent: 70,
        max_file_kb: None,
    },
    OptimizePreset {
        key: "under-500kb",
        label: "Under 500 KB",
        format: QuickAccessOptimizeFormat::Webp,
        quality_percent: 92,
        max_file_kb: Some(500),
    },
    OptimizePreset {
        key: "under-1mb",
        label: "Under 1 MB",
        format: QuickAccessOptimizeFormat::Webp,
        quality_percent: 95,
        max_file_kb: Some(1000),
    },
    OptimizePreset {
        key: "lossless",
        label: "Lossless PNG",
        format: QuickAccessOptimizeFormat::Png,
        quality_percent: 100,
        max_file_kb: None,
    },
];

/// Looks a preset up by key, ignoring case and a leading `preset:` (the menu's action prefix).
pub fn find_optimize_preset(key: &str) -> Option<&'static OptimizePreset> {
    let key = key.trim();
    let key = key.strip_prefix("preset:").unwrap_or(key);
    OPTIMIZE_PRESETS
        .iter()
        .find(|p| p.key.eq_ignore_ascii_case(key))
}

/// The presets a saved "shown in the Optimize menu" list selects, in menu order. An empty list shows
/// none; a list with no name this version knows (settings from before presets had names) shows all.
pub fn enabled_optimize_presets(saved: &[String]) -> Vec<&'static OptimizePreset> {
    if saved.is_empty() {
        return Vec::new();
    }
    let chosen: Vec<&'static OptimizePreset> = OPTIMIZE_PRESETS
        .iter()
        .filter(|p| saved.iter().any(|s| s.eq_ignore_ascii_case(p.key)))
        .collect();
    if chosen.is_empty() {
        OPTIMIZE_PRESETS.iter().collect()
    } else {
        chosen
    }
}

/// Every preset key, the default for "shown in the Optimize menu".
pub fn all_optimize_preset_keys() -> Vec<String> {
    OPTIMIZE_PRESETS.iter().map(|p| p.key.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_readable_names() {
        let mut seen = std::collections::HashSet::new();
        for p in OPTIMIZE_PRESETS {
            assert!(seen.insert(p.key), "duplicate key {}", p.key);
            assert!(
                p.key
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{} is not a lowercase-with-dashes name",
                p.key
            );
            assert!((10..=100).contains(&p.quality_percent));
        }
    }

    #[test]
    fn lookup_accepts_the_menu_prefix_and_any_case() {
        assert_eq!(find_optimize_preset("web").unwrap().key, "web");
        assert_eq!(
            find_optimize_preset("preset:Under-500KB").unwrap().key,
            "under-500kb"
        );
        assert!(find_optimize_preset("balanced").is_none());
        assert!(find_optimize_preset("550e8400-e29b-41d4-a716-446655440000").is_none());
    }

    #[test]
    fn the_size_limit_becomes_bytes() {
        let p = find_optimize_preset("under-1mb").unwrap();
        assert_eq!(p.settings().max_file_size, Some(1000 * 1024));
        assert_eq!(
            find_optimize_preset("web")
                .unwrap()
                .settings()
                .max_file_size,
            None
        );
    }

    #[test]
    fn saved_lists_select_presets_and_migrate_old_names() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            enabled_optimize_presets(&all_optimize_preset_keys()).len(),
            5
        );
        let only = enabled_optimize_presets(&list(&["lossless", "web"]));
        assert_eq!(
            only.iter().map(|p| p.key).collect::<Vec<_>>(),
            vec!["web", "lossless"]
        );
        assert!(
            enabled_optimize_presets(&[]).is_empty(),
            "an empty list hides the presets"
        );
        // Settings written before presets had names ("balanced", "compact") show everything.
        assert_eq!(
            enabled_optimize_presets(&list(&["balanced", "compact"])).len(),
            5
        );
    }
}
