use crate::preferences::{
    AnnotateClipboardImageBehavior, AnnotationShortcutModifier, AppearanceMode, CaptureHistoryType,
    CaptureToolbarConfig, ClipboardImageContentOption, CloudExpireTime, CloudProviderType,
    CloudShareLinkStyle, CloudUploadFloatingPosition, CustomOcrModel, HistoryBackgroundStyle,
    HistoryPanelPosition, ImageFormatOption, KeystrokeOverlayPosition, MagnifierSizeOption,
    MeasureAxis, MeasureUnit, MenuBarIconStyle, MenuBarItemKind, MenuBarPreferences, Preferences,
    PreferencesStore, QuickAccessActionSlot, QuickAccessAnimationStyle, QuickAccessPinZoomMode,
    QuickAccessPosition, QuickAccessTrackpadSwipeMode, RecordingMaxResolution, RecordingOutputMode,
    UpdateChannel, VideoFormat, VideoQuality,
};
use crate::shortcuts::{
    AnnotateActionShortcutKind, AnnotationToolType, GlobalShortcutKind, ModifierMask,
    OverlayShortcutKind, QuickAccessActionKind, ShortcutConfig, VideoEditorActionShortcutKind,
    is_reserved_video_editor_combo, parse_toml_modifiers,
};
use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use snapshotty_core::{AppLanguage, Color, SnapshottyPaths};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const CONFIG_SCHEMA_VERSION: i64 = 1;
pub const SNAPSHOTTY_MIN_VERSION: &str = "1.0.0";

// =============================================================================
// TOML Writer (Deterministic, Diff-Friendly)
// =============================================================================

struct TomlWriter {
    lines: Vec<String>,
}

impl TomlWriter {
    fn new() -> Self {
        Self { lines: Vec::new() }
    }

    fn finish(self) -> String {
        if self.lines.is_empty() {
            String::new()
        } else {
            self.lines.join("\n") + "\n"
        }
    }

    fn root_int(&mut self, key: &str, value: i64) {
        self.lines.push(format!("{key} = {value}"));
    }

    fn root_str(&mut self, key: &str, value: &str) {
        self.lines.push(format!("{key} = {}", Self::quote(value)));
    }

    fn section(&mut self, name: &str) {
        if !self.lines.is_empty() && self.lines.last().map(|s| !s.is_empty()).unwrap_or(false) {
            self.lines.push(String::new());
        }
        self.lines.push(format!("[{name}]"));
    }

    fn kv_str(&mut self, key: &str, value: &str) {
        self.lines.push(format!("{key} = {}", Self::quote(value)));
    }

    fn kv_bool(&mut self, key: &str, value: bool) {
        self.lines
            .push(format!("{key} = {}", if value { "true" } else { "false" }));
    }

    fn kv_int(&mut self, key: &str, value: i64) {
        self.lines.push(format!("{key} = {value}"));
    }

    fn kv_float(&mut self, key: &str, value: f64) {
        let formatted = if (value.fract()).abs() < 1e-12 {
            format!("{value:.1}")
        } else {
            format!("{value}")
        };
        self.lines.push(format!("{key} = {formatted}"));
    }

    fn kv_str_array(&mut self, key: &str, values: &[String]) {
        let encoded: Vec<String> = values.iter().map(|v| Self::quote(v)).collect();
        self.lines.push(format!("{key} = [{}]", encoded.join(", ")));
    }

    fn quote(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
}

// =============================================================================
// ConfigurationExporter
// =============================================================================

pub struct ConfigurationExporter;

impl ConfigurationExporter {
    /// Exports deterministic, diff-friendly TOML configuration.
    /// Excludes secrets, history, approved CLI callers, custom uploader definitions,
    /// CLI paths, and consented AI providers.
    pub fn export(prefs: &Preferences, automations: &serde_json::Value) -> String {
        let mut w = Self::write_all_but_automations(prefs);
        Self::write_automations(&mut w, automations);

        w.finish()
    }

    /// Like [`Self::export`], but the `[automations]` section is supplied as finished TOML (it must
    /// start with its own `[automations]` header). The automations crate owns that format, with
    /// round-trip, review and hotkey handling that the generic JSON writer cannot express.
    pub fn export_with_automations_toml(prefs: &Preferences, automations_toml: &str) -> String {
        let base = Self::write_all_but_automations(prefs).finish();
        format!("{}\n\n{}", base.trim_end(), automations_toml.trim_start())
    }

    fn write_all_but_automations(prefs: &Preferences) -> TomlWriter {
        let mut w = TomlWriter::new();
        w.root_int("schema_version", CONFIG_SCHEMA_VERSION);
        w.root_str("snapshotty_min_version", SNAPSHOTTY_MIN_VERSION);

        Self::write_general(&mut w, prefs);
        Self::write_menu_bar(&mut w, prefs);
        Self::write_capture(&mut w, prefs);
        Self::write_recording(&mut w, prefs);
        Self::write_quick_access(&mut w, prefs);
        Self::write_history(&mut w, prefs);
        Self::write_cloud(&mut w, prefs);
        Self::write_annotate(&mut w, prefs);
        Self::write_shortcuts(&mut w, prefs);
        w
    }

    fn collapse_home(path: &str) -> String {
        let Some(home) = dirs::home_dir() else {
            return path.to_string();
        };
        let home_str = home.to_string_lossy();
        if path == home_str.as_ref() {
            "~".to_string()
        } else if let Some(rest) = path.strip_prefix(&format!("{home_str}/")) {
            format!("~/{rest}")
        } else {
            path.to_string()
        }
    }

    fn expand_home(path: &str) -> String {
        if path == "~" {
            return dirs::home_dir()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string());
        }
        if let Some(rest) = path.strip_prefix("~/")
            && let Some(home) = dirs::home_dir()
        {
            return home.join(rest).to_string_lossy().into_owned();
        }
        path.to_string()
    }

    fn write_general(w: &mut TomlWriter, prefs: &Preferences) {
        w.section("general");
        w.kv_str("language", prefs.general.language.code());
        w.kv_str("appearance", prefs.general.appearance.raw_value());
        w.kv_bool("use_liquid_glass", prefs.general.use_liquid_glass);
        w.kv_bool("play_sounds", prefs.general.play_sounds);
        w.kv_bool("url_scheme_enabled", prefs.general.url_scheme_enabled);
        w.kv_bool("cli_enabled", prefs.general.cli_enabled);
        w.kv_bool("show_menu_bar_icon", prefs.general.show_menu_bar_icon);
        w.kv_bool("start_at_login", prefs.general.start_at_login);
        w.kv_str(
            "export_location",
            &Self::collapse_home(&prefs.general.export_location),
        );

        w.section("updates");
        w.kv_bool("check_automatically", prefs.updates.check_automatically);
        w.kv_bool(
            "download_automatically",
            prefs.updates.download_automatically,
        );
        w.kv_str("channel", prefs.updates.channel.raw_value());

        w.section("diagnostics");
        w.kv_bool("enabled", prefs.general.diagnostics_enabled);
        w.kv_int(
            "retention_days",
            i64::from(prefs.general.diagnostics_retention_days),
        );
    }

    fn write_menu_bar(w: &mut TomlWriter, prefs: &Preferences) {
        w.section("menu_bar");
        w.kv_str("icon_style", prefs.menu_bar.icon_style.raw_value());
        w.kv_bool("show_item_icons", prefs.menu_bar.show_item_icons);
        let order: Vec<String> = prefs
            .menu_bar
            .item_order
            .iter()
            .map(|k| k.raw_value().to_string())
            .collect();
        w.kv_str_array("item_order", &order);
        let mut hidden: Vec<String> = prefs
            .menu_bar
            .hidden_items
            .iter()
            .map(|k| k.raw_value().to_string())
            .collect();
        hidden.sort();
        w.kv_str_array("hidden_items", &hidden);
    }

    fn write_capture(w: &mut TomlWriter, prefs: &Preferences) {
        w.section("capture");
        w.kv_bool("hide_desktop_icons", prefs.capture.hide_desktop_icons);
        w.kv_bool("hide_desktop_widgets", prefs.capture.hide_desktop_widgets);

        w.section("capture.naming");
        w.kv_str("screenshot_template", &prefs.capture.screenshot_template);
        w.kv_str("recording_template", &prefs.capture.recording_template);

        w.section("capture.screenshot");
        w.kv_str("format", prefs.capture.screenshot_format.raw_value());
        w.kv_str(
            "clipboard_content",
            prefs.capture.clipboard_content.raw_value(),
        );
        w.kv_bool(
            "include_snapshotty",
            prefs.capture.screenshot_include_own_app,
        );
        w.kv_bool("show_cursor", prefs.capture.screenshot_show_cursor);
        w.kv_bool("freeze_area", prefs.capture.freeze_area);
        w.kv_int(
            "delayed_capture_seconds",
            i64::from(prefs.capture.delayed_capture_seconds),
        );
        w.kv_bool(
            "show_selection_area_overlay",
            prefs.capture.show_selection_area_overlay,
        );
        w.kv_bool(
            "reverse_magnifier_zoom_direction",
            prefs.capture.reverse_magnifier_zoom_direction,
        );
        w.kv_bool(
            "show_magnifier_by_default",
            prefs.capture.show_magnifier_by_default,
        );
        w.kv_bool(
            "show_magnifier_color_panel",
            prefs.capture.show_magnifier_color_panel,
        );
        w.kv_str("magnifier_size", prefs.capture.magnifier_size.raw_value());
        w.kv_bool("include_window_shadow", prefs.capture.include_window_shadow);

        w.section("capture.scrolling");
        w.kv_bool("show_hints", prefs.capture.scrolling_show_hints);

        w.section("capture.ocr");
        w.kv_bool(
            "success_notification",
            prefs.ocr_translate.ocr_success_notification,
        );
        w.kv_str("selected_model", &prefs.ocr_translate.ocr_selected_model);
        let models_json =
            Self::deterministic_custom_models_json(&prefs.ocr_translate.ocr_custom_models);
        w.kv_str("custom_models", &models_json);

        w.section("capture.translate");
        w.kv_str(
            "target_language",
            prefs
                .ocr_translate
                .translate_target_language
                .as_deref()
                .unwrap_or(""),
        );
        w.kv_str(
            "selected_engine",
            &prefs.ocr_translate.translate_selected_engine,
        );

        w.section("capture.object_cutout");
        w.kv_bool("auto_crop", prefs.capture.background_cutout_auto_crop);

        w.section("capture.after.screenshot");
        w.kv_bool("save", prefs.capture.after_capture.screenshot.save);
        w.kv_bool(
            "quick_access",
            prefs.capture.after_capture.screenshot.quick_access,
        );
        w.kv_bool(
            "copy_file",
            prefs.capture.after_capture.screenshot.copy_file,
        );
        w.kv_bool(
            "open_annotate",
            prefs.capture.after_capture.screenshot.open_annotate,
        );

        w.section("capture.after.recording");
        w.kv_bool("save", prefs.capture.after_capture.recording.save);
        w.kv_bool(
            "quick_access",
            prefs.capture.after_capture.recording.quick_access,
        );
        w.kv_bool("copy_file", prefs.capture.after_capture.recording.copy_file);
        w.kv_bool(
            "open_annotate",
            prefs.capture.after_capture.recording.open_annotate,
        );

        w.section("capture.toolbar");
        w.kv_bool("show_for_area", prefs.capture.toolbar.show_for_area);
        let dc = prefs
            .capture
            .toolbar
            .double_click
            .as_ref()
            .map(|i| i.token())
            .unwrap_or_else(|| "none".to_string());
        w.kv_str("double_click", &dc);
        w.kv_str_array("buttons", &prefs.capture.toolbar.toml_buttons());
        w.kv_str_array("hidden", &prefs.capture.toolbar.toml_hidden());
    }

    fn deterministic_custom_models_json(models: &[CustomOcrModel]) -> String {
        if models.is_empty() {
            return "[]".to_string();
        }
        // Strip has_api_key=true or keep deterministic sorted-key JSON; API keys never exported.
        let mut sanitized: Vec<serde_json::Value> = models
            .iter()
            .map(|m| {
                let mut map = serde_json::Map::new();
                map.insert(
                    "baseURL".into(),
                    serde_json::Value::String(m.base_url.clone()),
                );
                map.insert(
                    "createdAt".into(),
                    serde_json::to_value(m.created_at).unwrap_or_default(),
                );
                map.insert("hasAPIKey".into(), serde_json::Value::Bool(m.has_api_key));
                map.insert(
                    "id".into(),
                    serde_json::Value::String(m.id.hyphenated().to_string()),
                );
                map.insert(
                    "modelIdentifier".into(),
                    serde_json::Value::String(m.model_identifier.clone()),
                );
                map.insert("name".into(), serde_json::Value::String(m.name.clone()));
                if let Some(p) = &m.prompt {
                    map.insert("prompt".into(), serde_json::Value::String(p.clone()));
                }
                map.insert(
                    "updatedAt".into(),
                    serde_json::to_value(m.updated_at).unwrap_or_default(),
                );
                serde_json::Value::Object(map)
            })
            .collect();
        sanitized.sort_by(|a, b| {
            let aid = a.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let bid = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
            aid.cmp(bid)
        });
        serde_json::to_string(&sanitized).unwrap_or_else(|_| "[]".to_string())
    }

    fn write_recording(w: &mut TomlWriter, prefs: &Preferences) {
        let r = &prefs.recording;
        w.section("recording");
        w.kv_str("format", r.recording_format.raw_value());
        w.kv_str("quality", r.recording_quality.raw_value());
        w.kv_str("max_resolution", r.recording_max_resolution.raw_value());
        w.kv_int("fps", i64::from(r.recording_fps));
        w.kv_str("output_mode", r.recording_output_mode.raw_value());
        w.kv_bool("capture_system_audio", r.recording_capture_audio);
        w.kv_bool("capture_microphone", r.recording_capture_microphone);
        w.kv_str("microphone_device_id", &r.recording_microphone_device_id);
        w.kv_bool("remember_last_area", r.recording_remember_last_area);
        w.kv_bool("include_snapshotty", r.recording_include_own_app);
        w.kv_bool("show_cursor", r.recording_show_cursor);
        w.kv_bool("studio_mode", r.recording_studio_mode);
        w.kv_bool("dim_non_selected_area", r.recording_dim_non_selected_area);
        w.kv_bool("highlight_clicks", r.recording_highlight_clicks);
        w.kv_bool("show_keystrokes", r.recording_show_keystrokes);
        w.kv_float(
            "video_editor_zoom_transition_duration",
            r.video_editor_zoom_transition_duration,
        );
        w.kv_str(
            "video_editor_caption_language",
            r.video_editor_caption_language.as_deref().unwrap_or(""),
        );

        w.section("recording.mouse_highlight");
        w.kv_float("size", r.mouse_highlight.size);
        w.kv_float("animation_duration", r.mouse_highlight.animation_duration);
        w.kv_str("color", &r.mouse_highlight.color);
        w.kv_float("opacity", r.mouse_highlight.opacity);
        w.kv_int("ripple_count", i64::from(r.mouse_highlight.ripple_count));

        w.section("recording.keystrokes");
        w.kv_float("font_size", r.keystroke_overlay.font_size);
        w.kv_str("position", r.keystroke_overlay.position.raw_value());
        w.kv_float("display_duration", r.keystroke_overlay.display_duration);

        w.section("recording.annotation_shortcuts");
        w.kv_str("modifier", r.recording_annotation_modifier.raw_value());
        w.kv_float("hold_duration", r.recording_annotation_hold_duration);
    }

    fn write_quick_access(w: &mut TomlWriter, prefs: &Preferences) {
        let qa = &prefs.quick_access;
        w.section("quick_access");
        w.kv_bool("enabled", qa.enabled);
        w.kv_bool("play_sounds", qa.play_sounds);
        w.kv_bool("open_in_finder_after_save", qa.open_in_finder_after_save);
        w.kv_str("position", qa.position.raw_value());
        w.kv_bool("auto_dismiss", qa.auto_dismiss);
        w.kv_float("auto_dismiss_delay", qa.auto_dismiss_delay);
        w.kv_bool("pause_countdown_on_hover", qa.pause_countdown_on_hover);
        w.kv_float("overlay_scale", qa.overlay_scale);
        w.kv_bool("drag_drop", qa.drag_drop);
        w.kv_bool(
            "two_finger_swipe_to_dismiss",
            qa.two_finger_swipe_to_dismiss,
        );
        w.kv_bool(
            "swipe_toward_edge_collapses",
            qa.swipe_toward_edge_collapses,
        );
        w.kv_float("swipe_sensitivity", qa.swipe_sensitivity);
        w.kv_str("trackpad_swipe_mode", qa.trackpad_swipe_mode.raw_value());
        w.kv_str("pin_zoom_mode", qa.pin_zoom_mode.raw_value());
        w.kv_str(
            "swipe_left_action",
            qa.swipe_left_action
                .map(|a| a.raw_value())
                .unwrap_or("none"),
        );
        w.kv_str(
            "swipe_right_action",
            qa.swipe_right_action
                .map(|a| a.raw_value())
                .unwrap_or("none"),
        );
        w.kv_bool("hide_card_when_window_open", qa.hide_card_when_window_open);
        w.kv_str("animation_style", qa.animation_style.raw_value());
        let order: Vec<String> = qa
            .actions_order
            .iter()
            .map(|a| a.raw_value().to_string())
            .collect();
        w.kv_str_array("actions_order", &order);
        let mut enabled: Vec<String> = qa
            .enabled_actions
            .iter()
            .map(|a| a.raw_value().to_string())
            .collect();
        enabled.sort();
        w.kv_str_array("enabled_actions", &enabled);

        w.section("quick_access.slots");
        for slot in QuickAccessActionSlot::ALL {
            let val = qa
                .slot_assignments
                .get(&slot)
                .map(|a| a.raw_value())
                .unwrap_or("");
            w.kv_str(slot.config_key(), val);
        }
    }

    fn write_history(w: &mut TomlWriter, prefs: &Preferences) {
        let h = &prefs.history;
        w.section("history");
        w.kv_bool("enabled", h.enabled);
        w.kv_int("retention_days", i64::from(h.retention_days));
        w.kv_int("max_count", i64::from(h.max_count));
        w.kv_str("background_style", h.background_style.raw_value());
        w.kv_bool("open_on_launch", h.open_on_launch);

        w.section("history.floating");
        w.kv_bool("enabled", h.floating_enabled);
        w.kv_str("position", h.floating_position.raw_value());
        w.kv_str(
            "default_filter",
            h.default_filter.map(|f| f.raw_value()).unwrap_or("all"),
        );
        w.kv_int(
            "max_displayed_items",
            i64::from(h.floating_max_displayed_items),
        );
        w.kv_float("scale", h.floating_scale);
        w.kv_int("auto_clear_days", i64::from(h.floating_auto_clear_days));
    }

    fn write_cloud(w: &mut TomlWriter, prefs: &Preferences) {
        let c = &prefs.cloud;
        w.section("cloud");
        w.kv_str("provider", c.provider.raw_value());
        match c.provider {
            CloudProviderType::GoogleDrive => {
                w.kv_str("folder_name", &c.google_drive_folder);
            }
            CloudProviderType::CustomHttp => {
                let id_str = c
                    .custom_uploader_id
                    .map(|u| u.hyphenated().to_string())
                    .unwrap_or_default();
                w.kv_str("custom_uploader", &id_str);
            }
            CloudProviderType::Imgbb => {
                w.kv_str("expire_time", c.expire_time.raw_value());
            }
            CloudProviderType::AwsS3 | CloudProviderType::CloudflareR2 => {
                w.kv_str("bucket", &c.bucket);
                w.kv_str("region", &c.region);
                w.kv_str("endpoint", &c.endpoint);
                w.kv_str("custom_domain", &c.custom_domain);
                w.kv_str("expire_time", c.expire_time.raw_value());
                w.kv_str("share_link_style", c.share_link_style.raw_value());
            }
        }
        w.kv_str(
            "uploads_window_position",
            c.uploads_floating_position.raw_value(),
        );
    }

    fn write_annotate(w: &mut TomlWriter, prefs: &Preferences) {
        let a = &prefs.annotate;
        w.section("annotate");
        w.kv_str(
            "clipboard_image_open_behavior",
            a.clipboard_image_open_behavior.raw_value(),
        );
        w.kv_str("default_tool", a.default_tool.raw_value());
        w.kv_bool("remember_last_tool", a.remember_last_tool);
        w.kv_bool("close_after_drag", a.close_after_drag);
        w.kv_bool("bring_forward_after_drag", a.bring_forward_after_drag);
        w.kv_bool("quick_properties_sync", a.quick_properties_sync);
        w.kv_bool("combine_save_as_edit", a.combine_save_as_edit);
        w.kv_bool("auto_expand_canvas", a.auto_expand_canvas);
        w.kv_bool("crop_snap_to_edges", a.crop_snap_to_edges);
        w.kv_bool("highlighter_text_snapping", a.highlighter_text_snapping);
        w.kv_str("measure_unit", a.measure_unit.raw_value());
        w.kv_str("measure_axis", a.measure_axis.raw_value());

        w.section("annotate.ai");
        w.kv_str("provider", &a.ai_provider);
        w.kv_bool("send_image", a.ai_send_image);
        w.kv_float("cli_timeout", a.ai_cli_timeout);
        for cli in ["claude", "codex", "opencode"] {
            w.kv_str(
                &format!("{cli}_model"),
                a.ai_cli_models.get(cli).map(String::as_str).unwrap_or(""),
            );
            w.kv_str(
                &format!("{cli}_effort"),
                a.ai_cli_efforts.get(cli).map(String::as_str).unwrap_or(""),
            );
        }
    }

    fn write_shortcut_values(w: &mut TomlWriter, shortcut: Option<&ShortcutConfig>) {
        match shortcut {
            Some(sc) => {
                w.kv_str("key", &sc.key);
                w.kv_str_array("modifiers", &sc.modifiers.to_toml_strings());
            }
            None => {
                w.kv_str("key", "");
                w.kv_str_array("modifiers", &[]);
            }
        }
    }

    fn write_shortcuts(w: &mut TomlWriter, prefs: &Preferences) {
        let s = &prefs.shortcuts;
        w.section("shortcuts");
        w.kv_bool("enabled", s.enabled);

        for kind in GlobalShortcutKind::ALL {
            w.section(&format!("shortcuts.global.{}", kind.config_key()));
            w.kv_bool("enabled", s.is_global_enabled(kind));
            Self::write_shortcut_values(w, s.global_shortcut(kind));
        }

        for kind in OverlayShortcutKind::ALL {
            w.section(kind.config_section());
            let sc = s.overlay_shortcut(kind);
            w.kv_bool("enabled", sc.is_some());
            Self::write_shortcut_values(w, sc);
        }

        w.section("shortcuts.quick_access.edit_latest_capture");
        w.kv_bool("enabled", prefs.quick_access.open_editor_shortcut_enabled);
        Self::write_shortcut_values(w, prefs.quick_access.open_editor_shortcut.as_ref());

        w.section("shortcuts.quick_access.card_actions");
        w.kv_bool("enabled", s.quick_access_card_actions_enabled);
        for action in QuickAccessActionKind::ALL {
            w.section(&format!(
                "shortcuts.quick_access.card_actions.{}",
                action.config_key()
            ));
            w.kv_bool("enabled", s.is_quick_access_card_enabled(action));
            Self::write_shortcut_values(w, s.quick_access_card_shortcut(action));
        }

        w.section("shortcuts.annotate_tools");
        let mut disabled_tools: Vec<String> = AnnotationToolType::CONFIGURABLE_TOOLS
            .into_iter()
            .filter(|&t| !s.is_annotate_tool_enabled(t))
            .map(|t| t.raw_value().to_string())
            .collect();
        disabled_tools.sort();
        w.kv_str_array("disabled", &disabled_tools);
        for tool in AnnotationToolType::CONFIGURABLE_TOOLS {
            let val = s
                .annotate_tool_key(tool)
                .map(|c| c.to_string())
                .unwrap_or_default();
            w.kv_str(tool.raw_value(), &val);
        }

        w.section("shortcuts.annotate_actions");
        let mut disabled_actions: Vec<String> = AnnotateActionShortcutKind::ALL
            .into_iter()
            .filter(|&k| !s.is_annotate_action_enabled(k))
            .map(|k| k.raw_value().to_string())
            .collect();
        disabled_actions.sort();
        w.kv_str_array("disabled", &disabled_actions);
        for kind in AnnotateActionShortcutKind::ALL {
            w.section(&format!("shortcuts.annotate_actions.{}", kind.config_key()));
            w.kv_bool("enabled", s.is_annotate_action_enabled(kind));
            Self::write_shortcut_values(w, s.annotate_action_shortcut(kind));
        }

        for kind in VideoEditorActionShortcutKind::ALL {
            w.section(&format!("shortcuts.video_editor.{}", kind.config_key()));
            w.kv_bool("enabled", s.is_video_editor_enabled(kind));
            Self::write_shortcut_values(w, s.video_editor_shortcut(kind));
        }
    }

    fn write_automations(w: &mut TomlWriter, automations: &serde_json::Value) {
        w.section("automations");
        let Some(obj) = automations.as_object() else {
            return;
        };
        let mut entries: Vec<(&String, &serde_json::Value)> = obj.iter().collect();
        entries.sort_by(|a, b| {
            let oa =
                a.1.get("order")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MAX);
            let ob =
                b.1.get("order")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MAX);
            oa.cmp(&ob).then_with(|| a.0.cmp(b.0))
        });
        for (id, val) in entries {
            let Some(table) = val.as_object() else {
                continue;
            };
            w.section(&format!("automations.{id}"));
            let mut scalar_keys: Vec<&String> =
                table.keys().filter(|k| k.as_str() != "steps").collect();
            scalar_keys.sort();
            for k in scalar_keys {
                if let Some(v) = table.get(k) {
                    Self::write_json_scalar(w, k, v);
                }
            }
            if let Some(steps) = table.get("steps").and_then(|v| v.as_object()) {
                let mut step_keys: Vec<&String> = steps.keys().collect();
                step_keys.sort();
                for sk in step_keys {
                    if let Some(step_obj) = steps.get(sk).and_then(|v| v.as_object()) {
                        w.section(&format!("automations.{id}.steps.{sk}"));
                        let mut fkeys: Vec<&String> = step_obj.keys().collect();
                        fkeys.sort();
                        for fk in fkeys {
                            if let Some(fv) = step_obj.get(fk) {
                                if fk == "predicates"
                                    && let Some(pred_tbl) = fv.as_object()
                                {
                                    let mut pkeys: Vec<&String> = pred_tbl.keys().collect();
                                    pkeys.sort();
                                    for pk in pkeys {
                                        if let Some(pobj) =
                                            pred_tbl.get(pk).and_then(|v| v.as_object())
                                        {
                                            w.section(&format!(
                                                "automations.{id}.steps.{sk}.predicates.{pk}"
                                            ));
                                            let mut pfkeys: Vec<&String> = pobj.keys().collect();
                                            pfkeys.sort();
                                            for pfk in pfkeys {
                                                if let Some(pfv) = pobj.get(pfk) {
                                                    Self::write_json_scalar(w, pfk, pfv);
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    Self::write_json_scalar(w, fk, fv);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn write_json_scalar(w: &mut TomlWriter, key: &str, value: &serde_json::Value) {
        match value {
            serde_json::Value::Bool(b) => w.kv_bool(key, *b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    w.kv_int(key, i);
                } else if let Some(f) = n.as_f64() {
                    w.kv_float(key, f);
                }
            }
            serde_json::Value::String(s) => w.kv_str(key, s),
            serde_json::Value::Array(arr) => {
                if arr.iter().all(|v| v.is_string()) {
                    let strings: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect();
                    w.kv_str_array(key, &strings);
                }
            }
            serde_json::Value::Null | serde_json::Value::Object(_) => {}
        }
    }
}

// =============================================================================
// ConfigurationImporter & Validation
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub path: String,
    pub message: String,
}

impl ConfigError {
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

type MutationFn = Box<dyn FnOnce(&mut Preferences)>;

pub struct ValidatedConfigImport {
    mutations: Vec<MutationFn>,
    pub automations: Option<serde_json::Value>,
    pub warnings: Vec<String>,
    pub applied_change_count: usize,
}

impl ValidatedConfigImport {
    pub fn apply_to(self, prefs: &mut Preferences) -> usize {
        let count = self.mutations.len();
        for m in self.mutations {
            m(prefs);
        }
        count
    }
}

struct TomlReader<'a> {
    root: &'a toml::Table,
    errors: Vec<ConfigError>,
    warnings: Vec<String>,
}

impl<'a> TomlReader<'a> {
    fn new(root: &'a toml::Table) -> Self {
        Self {
            root,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn value(&self, path: &[&str]) -> Option<&'a toml::Value> {
        let mut current: &'a toml::Table = self.root;
        for (idx, &seg) in path.iter().enumerate() {
            let val = current.get(seg)?;
            if idx + 1 == path.len() {
                return Some(val);
            }
            current = val.as_table()?;
        }
        None
    }

    fn dotted(path: &[&str]) -> String {
        path.join(".")
    }

    fn get_str(&mut self, path: &[&str]) -> Option<String> {
        let val = self.value(path)?;
        match val.as_str() {
            Some(s) => Some(s.to_string()),
            None => {
                self.errors
                    .push(ConfigError::new(Self::dotted(path), "must be a string"));
                None
            }
        }
    }

    fn get_bool(&mut self, path: &[&str]) -> Option<bool> {
        let val = self.value(path)?;
        match val.as_bool() {
            Some(b) => Some(b),
            None => {
                self.errors
                    .push(ConfigError::new(Self::dotted(path), "must be a boolean"));
                None
            }
        }
    }

    fn get_int(&mut self, path: &[&str]) -> Option<i64> {
        let val = self.value(path)?;
        match val.as_integer() {
            Some(i) => Some(i),
            None => {
                self.errors
                    .push(ConfigError::new(Self::dotted(path), "must be an integer"));
                None
            }
        }
    }

    fn get_float(&mut self, path: &[&str]) -> Option<f64> {
        let val = self.value(path)?;
        if let Some(f) = val.as_float() {
            Some(f)
        } else if let Some(i) = val.as_integer() {
            Some(i as f64)
        } else {
            self.errors
                .push(ConfigError::new(Self::dotted(path), "must be a number"));
            None
        }
    }

    fn get_str_array(&mut self, path: &[&str]) -> Option<Vec<String>> {
        let val = self.value(path)?;
        let Some(arr) = val.as_array() else {
            self.errors.push(ConfigError::new(
                Self::dotted(path),
                "must be an array of strings",
            ));
            return None;
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str() else {
                self.errors.push(ConfigError::new(
                    Self::dotted(path),
                    "must be an array of strings",
                ));
                return None;
            };
            out.push(s.to_string());
        }
        Some(out)
    }

    fn push_err(&mut self, path: &[&str], msg: impl Into<String>) {
        self.errors.push(ConfigError::new(Self::dotted(path), msg));
    }

    fn push_warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
}

pub struct ConfigurationImporter;

impl ConfigurationImporter {
    pub fn parse_and_validate(
        toml_str: &str,
    ) -> std::result::Result<ValidatedConfigImport, Vec<ConfigError>> {
        let parsed: toml::Value = toml::from_str(toml_str)
            .map_err(|e| vec![ConfigError::new("", format!("TOML syntax error: {e}"))])?;
        let Some(table) = parsed.as_table() else {
            return Err(vec![ConfigError::new(
                "",
                "Root TOML value must be a table",
            )]);
        };

        let mut reader = TomlReader::new(table);
        let mut mutations: Vec<MutationFn> = Vec::new();

        if let Some(version) = reader.get_int(&["schema_version"])
            && version != CONFIG_SCHEMA_VERSION
        {
            reader.push_err(
                    &["schema_version"],
                    format!(
                        "Unsupported schema_version {version}. Snapshotty supports schema_version {CONFIG_SCHEMA_VERSION}."
                    ),
                );
        }

        Self::collect_general(&mut reader, &mut mutations);
        Self::collect_menu_bar(&mut reader, &mut mutations);
        Self::collect_capture(&mut reader, &mut mutations);
        Self::collect_recording(&mut reader, &mut mutations);
        Self::collect_quick_access(&mut reader, &mut mutations);
        Self::collect_history(&mut reader, &mut mutations);
        Self::collect_cloud(&mut reader, &mut mutations);
        Self::collect_annotate(&mut reader, &mut mutations);
        Self::collect_shortcuts(&mut reader, &mut mutations);
        let automations = Self::collect_automations(&mut reader);

        if !reader.errors.is_empty() {
            return Err(reader.errors);
        }

        let applied_change_count = mutations.len();
        Ok(ValidatedConfigImport {
            mutations,
            automations,
            warnings: reader.warnings,
            applied_change_count,
        })
    }

    fn collect_general(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(lang) = r.get_str(&["general", "language"]) {
            let lower = lang.trim().to_ascii_lowercase();
            let valid = if lower == "system" {
                Some(AppLanguage::System)
            } else {
                let candidate = AppLanguage::from_code(&lang);
                if candidate == AppLanguage::En && !lower.starts_with("en") {
                    None
                } else {
                    Some(candidate)
                }
            };
            match valid {
                Some(l) => mutations.push(Box::new(move |p| p.general.language = l)),
                None => r.push_err(
                    &["general", "language"],
                    "must be system or a supported language identifier",
                ),
            }
        }
        if let Some(app) = r.get_str(&["general", "appearance"]) {
            match AppearanceMode::from_toml(&app) {
                Some(mode) => mutations.push(Box::new(move |p| p.general.appearance = mode)),
                None => r.push_err(&["general", "appearance"], "must be system, light, or dark"),
            }
        }
        if let Some(v) = r.get_bool(&["general", "use_liquid_glass"]) {
            mutations.push(Box::new(move |p| p.general.use_liquid_glass = v));
        }
        if let Some(v) = r.get_bool(&["general", "play_sounds"]) {
            mutations.push(Box::new(move |p| p.general.play_sounds = v));
        }
        if let Some(v) = r.get_bool(&["general", "url_scheme_enabled"]) {
            mutations.push(Box::new(move |p| p.general.url_scheme_enabled = v));
        }
        if let Some(v) = r.get_bool(&["general", "cli_enabled"]) {
            mutations.push(Box::new(move |p| p.general.cli_enabled = v));
        }
        if let Some(v) = r.get_bool(&["general", "show_menu_bar_icon"]) {
            mutations.push(Box::new(move |p| p.general.show_menu_bar_icon = v));
        }
        if let Some(v) = r.get_bool(&["general", "start_at_login"]) {
            mutations.push(Box::new(move |p| p.general.start_at_login = v));
        }
        if let Some(v) = r.get_str(&["general", "export_location"]) {
            let expanded = ConfigurationExporter::expand_home(&v);
            mutations.push(Box::new(move |p| p.general.export_location = expanded));
        }
        if r.get_bool(&["general", "allow_code_steps"]).is_some() {
            r.push_warn("general.allow_code_steps is local-only and ignored during TOML import");
        }

        if let Some(v) = r.get_bool(&["updates", "check_automatically"]) {
            mutations.push(Box::new(move |p| p.updates.check_automatically = v));
        }
        if let Some(v) = r.get_bool(&["updates", "download_automatically"]) {
            mutations.push(Box::new(move |p| p.updates.download_automatically = v));
        }
        if let Some(ch) = r.get_str(&["updates", "channel"]) {
            match UpdateChannel::from_toml(&ch) {
                Some(channel) => mutations.push(Box::new(move |p| p.updates.channel = channel)),
                None => r.push_err(&["updates", "channel"], "must be one of: stable, beta"),
            }
        }

        if let Some(v) = r.get_bool(&["diagnostics", "enabled"]) {
            mutations.push(Box::new(move |p| p.general.diagnostics_enabled = v));
        }
        if let Some(days) = r.get_int(&["diagnostics", "retention_days"]) {
            if (1..=30).contains(&days) {
                let d = days as u32;
                mutations.push(Box::new(move |p| p.general.diagnostics_retention_days = d));
            } else {
                r.push_err(&["diagnostics", "retention_days"], "must be in 1...30");
            }
        }
    }

    fn collect_menu_bar(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(raw) = r.get_str(&["menu_bar", "icon_style"]) {
            match MenuBarIconStyle::from_toml(&raw) {
                Some(style) => mutations.push(Box::new(move |p| p.menu_bar.icon_style = style)),
                None => r.push_err(
                    &["menu_bar", "icon_style"],
                    "menu_bar.icon_style is invalid",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["menu_bar", "show_item_icons"]) {
            mutations.push(Box::new(move |p| p.menu_bar.show_item_icons = v));
        }
        if let Some(arr) = r.get_str_array(&["menu_bar", "item_order"]) {
            let parsed: Vec<MenuBarItemKind> = arr
                .iter()
                .filter_map(|s| MenuBarItemKind::from_raw(s))
                .collect();
            let normalized = MenuBarPreferences::normalized_order(&parsed);
            mutations.push(Box::new(move |p| p.menu_bar.item_order = normalized));
        }
        if let Some(arr) = r.get_str_array(&["menu_bar", "hidden_items"]) {
            let hidden: BTreeSet<MenuBarItemKind> = arr
                .iter()
                .filter_map(|s| MenuBarItemKind::from_raw(s))
                .collect();
            mutations.push(Box::new(move |p| p.menu_bar.hidden_items = hidden));
        }
    }

    fn collect_capture(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_bool(&["capture", "hide_desktop_icons"]) {
            mutations.push(Box::new(move |p| p.capture.hide_desktop_icons = v));
        }
        if let Some(v) = r.get_bool(&["capture", "hide_desktop_widgets"]) {
            mutations.push(Box::new(move |p| p.capture.hide_desktop_widgets = v));
        }
        if let Some(v) = r.get_str(&["capture", "naming", "screenshot_template"]) {
            mutations.push(Box::new(move |p| p.capture.screenshot_template = v));
        }
        if let Some(v) = r.get_str(&["capture", "naming", "recording_template"]) {
            mutations.push(Box::new(move |p| p.capture.recording_template = v));
        }
        if let Some(fmt) = r.get_str(&["capture", "screenshot", "format"]) {
            match ImageFormatOption::from_toml(&fmt) {
                Some(opt) => {
                    mutations.push(Box::new(move |p| p.capture.screenshot_format = opt));
                }
                None => r.push_err(
                    &["capture", "screenshot", "format"],
                    "must be png, jpeg, webp, heic, or avif",
                ),
            }
        }
        if let Some(cc) = r.get_str(&["capture", "screenshot", "clipboard_content"]) {
            match ClipboardImageContentOption::from_toml(&cc) {
                Some(opt) => mutations.push(Box::new(move |p| p.capture.clipboard_content = opt)),
                None => r.push_err(
                    &["capture", "screenshot", "clipboard_content"],
                    "must be one of: image_and_file, image_only",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "include_snapshotty"]) {
            mutations.push(Box::new(move |p| p.capture.screenshot_include_own_app = v));
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "show_cursor"]) {
            mutations.push(Box::new(move |p| p.capture.screenshot_show_cursor = v));
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "freeze_area"]) {
            mutations.push(Box::new(move |p| p.capture.freeze_area = v));
        }
        if let Some(secs) = r.get_int(&["capture", "screenshot", "delayed_capture_seconds"]) {
            if matches!(secs, 3 | 5 | 10) {
                let val = secs as u32;
                mutations.push(Box::new(move |p| p.capture.delayed_capture_seconds = val));
            } else {
                r.push_err(
                    &["capture", "screenshot", "delayed_capture_seconds"],
                    "must be 3, 5, or 10",
                );
            }
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "show_selection_area_overlay"]) {
            mutations.push(Box::new(move |p| p.capture.show_selection_area_overlay = v));
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "reverse_magnifier_zoom_direction"])
        {
            mutations.push(Box::new(move |p| {
                p.capture.reverse_magnifier_zoom_direction = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "show_magnifier_by_default"]) {
            mutations.push(Box::new(move |p| p.capture.show_magnifier_by_default = v));
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "show_magnifier_color_panel"]) {
            mutations.push(Box::new(move |p| p.capture.show_magnifier_color_panel = v));
        }
        if let Some(sz) = r.get_str(&["capture", "screenshot", "magnifier_size"]) {
            match MagnifierSizeOption::from_toml(&sz) {
                Some(opt) => mutations.push(Box::new(move |p| p.capture.magnifier_size = opt)),
                None => r.push_err(
                    &["capture", "screenshot", "magnifier_size"],
                    "must be one of: small, medium, large",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["capture", "screenshot", "include_window_shadow"]) {
            mutations.push(Box::new(move |p| p.capture.include_window_shadow = v));
        }
        if let Some(v) = r.get_bool(&["capture", "scrolling", "show_hints"]) {
            mutations.push(Box::new(move |p| p.capture.scrolling_show_hints = v));
        }
        if let Some(v) = r.get_bool(&["capture", "ocr", "success_notification"]) {
            mutations.push(Box::new(move |p| {
                p.ocr_translate.ocr_success_notification = v
            }));
        }
        if let Some(v) = r.get_str(&["capture", "ocr", "selected_model"]) {
            let canonical = if v.starts_with("dl:") {
                "builtin".to_string()
            } else {
                v
            };
            mutations.push(Box::new(move |p| {
                p.ocr_translate.ocr_selected_model = canonical
            }));
        }
        if let Some(json) = r.get_str(&["capture", "ocr", "custom_models"]) {
            match serde_json::from_str::<Vec<CustomOcrModel>>(&json) {
                Ok(models) => {
                    let invalid = models.iter().any(|m| {
                        m.name.trim().is_empty()
                            || m.base_url.trim().is_empty()
                            || m.model_identifier.trim().is_empty()
                    });
                    if invalid {
                        r.push_err(
                            &["capture", "ocr", "custom_models"],
                            "entries must have non-empty name, baseURL, and modelIdentifier",
                        );
                    } else {
                        mutations.push(Box::new(move |p| {
                            p.ocr_translate.ocr_custom_models = models;
                        }));
                    }
                }
                Err(_) => r.push_err(
                    &["capture", "ocr", "custom_models"],
                    "must be a JSON array of custom model objects",
                ),
            }
        }
        if let Some(v) = r.get_str(&["capture", "translate", "target_language"]) {
            mutations.push(Box::new(move |p| {
                p.ocr_translate.translate_target_language =
                    if v.is_empty() { None } else { Some(v) };
            }));
        }
        if let Some(v) = r.get_str(&["capture", "translate", "selected_engine"]) {
            mutations.push(Box::new(move |p| {
                p.ocr_translate.translate_selected_engine = v;
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "object_cutout", "auto_crop"]) {
            mutations.push(Box::new(move |p| p.capture.background_cutout_auto_crop = v));
        }

        // After-capture matrix
        if let Some(v) = r.get_bool(&["capture", "after", "screenshot", "save"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.screenshot.save = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "screenshot", "quick_access"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.screenshot.quick_access = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "screenshot", "copy_file"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.screenshot.copy_file = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "screenshot", "open_annotate"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.screenshot.open_annotate = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "recording", "save"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.recording.save = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "recording", "quick_access"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.recording.quick_access = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "recording", "copy_file"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.recording.copy_file = v
            }));
        }
        if let Some(v) = r.get_bool(&["capture", "after", "recording", "open_annotate"]) {
            mutations.push(Box::new(move |p| {
                p.capture.after_capture.recording.open_annotate = v
            }));
        }

        // Capture toolbar
        let tb_buttons = r.get_str_array(&["capture", "toolbar", "buttons"]);
        let tb_hidden = r.get_str_array(&["capture", "toolbar", "hidden"]);
        let tb_double_click = r.get_str(&["capture", "toolbar", "double_click"]);
        let tb_show = r.get_bool(&["capture", "toolbar", "show_for_area"]);
        if tb_buttons.is_some() || tb_double_click.is_some() || tb_show.is_some() {
            let mut local_warnings = Vec::new();
            let preview = CaptureToolbarConfig::from_toml(
                tb_buttons.as_deref(),
                tb_hidden.as_deref(),
                tb_double_click.as_deref(),
                tb_show,
                &CaptureToolbarConfig::default(),
                &mut local_warnings,
            );
            let _ = preview;
            for w in local_warnings {
                r.push_warn(w);
            }
            mutations.push(Box::new(move |p| {
                let mut ignored_warnings = Vec::new();
                p.capture.toolbar = CaptureToolbarConfig::from_toml(
                    tb_buttons.as_deref(),
                    tb_hidden.as_deref(),
                    tb_double_click.as_deref(),
                    tb_show,
                    &p.capture.toolbar,
                    &mut ignored_warnings,
                );
            }));
        }
    }

    fn collect_recording(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_str(&["recording", "format"]) {
            match VideoFormat::from_toml(&v) {
                Some(f) => mutations.push(Box::new(move |p| p.recording.recording_format = f)),
                None => r.push_err(&["recording", "format"], "must be one of: mov, mp4"),
            }
        }
        if let Some(v) = r.get_str(&["recording", "quality"]) {
            match VideoQuality::from_toml(&v) {
                Some(q) => mutations.push(Box::new(move |p| p.recording.recording_quality = q)),
                None => r.push_err(
                    &["recording", "quality"],
                    "must be one of: high, medium, low",
                ),
            }
        }
        if let Some(v) = r.get_str(&["recording", "max_resolution"]) {
            match RecordingMaxResolution::from_toml(&v) {
                Some(res) => mutations.push(Box::new(move |p| {
                    p.recording.recording_max_resolution = res
                })),
                None => r.push_err(
                    &["recording", "max_resolution"],
                    "must be one of: auto, native, uhd4k, qhd1440, fhd1080, hd720, sd480",
                ),
            }
        }
        if let Some(fps) = r.get_int(&["recording", "fps"]) {
            if (1..=120).contains(&fps) {
                let f = fps as u32;
                mutations.push(Box::new(move |p| p.recording.recording_fps = f));
            } else {
                r.push_err(&["recording", "fps"], "must be in 1...120");
            }
        }
        if let Some(v) = r.get_str(&["recording", "output_mode"]) {
            match RecordingOutputMode::from_toml(&v) {
                Some(m) => mutations.push(Box::new(move |p| p.recording.recording_output_mode = m)),
                None => r.push_err(&["recording", "output_mode"], "must be one of: video, gif"),
            }
        }
        if let Some(v) = r.get_bool(&["recording", "capture_system_audio"]) {
            mutations.push(Box::new(move |p| p.recording.recording_capture_audio = v));
        }
        if let Some(v) = r.get_bool(&["recording", "capture_microphone"]) {
            mutations.push(Box::new(move |p| {
                p.recording.recording_capture_microphone = v
            }));
        }
        if let Some(v) = r.get_str(&["recording", "microphone_device_id"]) {
            mutations.push(Box::new(move |p| {
                p.recording.recording_microphone_device_id = v
            }));
        }
        if let Some(v) = r.get_bool(&["recording", "remember_last_area"]) {
            mutations.push(Box::new(move |p| {
                p.recording.recording_remember_last_area = v
            }));
        }
        if let Some(v) = r.get_bool(&["recording", "include_snapshotty"]) {
            mutations.push(Box::new(move |p| p.recording.recording_include_own_app = v));
        }
        if let Some(v) = r.get_bool(&["recording", "show_cursor"]) {
            mutations.push(Box::new(move |p| p.recording.recording_show_cursor = v));
        }
        if let Some(v) = r.get_bool(&["recording", "studio_mode"]) {
            mutations.push(Box::new(move |p| p.recording.recording_studio_mode = v));
        }
        if let Some(v) = r.get_bool(&["recording", "dim_non_selected_area"]) {
            mutations.push(Box::new(move |p| {
                p.recording.recording_dim_non_selected_area = v
            }));
        }
        if let Some(v) = r.get_bool(&["recording", "highlight_clicks"]) {
            mutations.push(Box::new(move |p| {
                p.recording.recording_highlight_clicks = v
            }));
        }
        if let Some(v) = r.get_bool(&["recording", "show_keystrokes"]) {
            mutations.push(Box::new(move |p| p.recording.recording_show_keystrokes = v));
        }
        if let Some(v) = r.get_float(&["recording", "video_editor_zoom_transition_duration"]) {
            if (0.15..=0.75).contains(&v) {
                mutations.push(Box::new(move |p| {
                    p.recording.video_editor_zoom_transition_duration = v
                }));
            } else {
                r.push_err(
                    &["recording", "video_editor_zoom_transition_duration"],
                    "must be in 0.15...0.75",
                );
            }
        }
        if let Some(v) = r.get_str(&["recording", "video_editor_caption_language"]) {
            let trimmed = v.trim().to_string();
            mutations.push(Box::new(move |p| {
                p.recording.video_editor_caption_language = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }));
        }

        // Mouse highlight
        if let Some(v) = r.get_float(&["recording", "mouse_highlight", "size"]) {
            if (20.0..=120.0).contains(&v) {
                mutations.push(Box::new(move |p| p.recording.mouse_highlight.size = v));
            } else {
                r.push_err(
                    &["recording", "mouse_highlight", "size"],
                    "must be in 20...120",
                );
            }
        }
        if let Some(v) = r.get_float(&["recording", "mouse_highlight", "animation_duration"]) {
            if (0.1..=3.0).contains(&v) {
                mutations.push(Box::new(move |p| {
                    p.recording.mouse_highlight.animation_duration = v
                }));
            } else {
                r.push_err(
                    &["recording", "mouse_highlight", "animation_duration"],
                    "must be in 0.1...3",
                );
            }
        }
        if let Some(hex) = r.get_str(&["recording", "mouse_highlight", "color"]) {
            if hex.trim().starts_with('#') {
                if let Some(parsed) = Color::from_hex_str(&hex) {
                    let norm = parsed.to_hex_alpha();
                    mutations.push(Box::new(move |p| p.recording.mouse_highlight.color = norm));
                } else {
                    r.push_err(
                        &["recording", "mouse_highlight", "color"],
                        "must be #RRGGBB or #RRGGBBAA",
                    );
                }
            } else {
                r.push_err(
                    &["recording", "mouse_highlight", "color"],
                    "must be #RRGGBB or #RRGGBBAA",
                );
            }
        }
        if let Some(v) = r.get_float(&["recording", "mouse_highlight", "opacity"]) {
            if (0.0..=1.0).contains(&v) {
                mutations.push(Box::new(move |p| p.recording.mouse_highlight.opacity = v));
            } else {
                r.push_err(
                    &["recording", "mouse_highlight", "opacity"],
                    "must be in 0...1",
                );
            }
        }
        if let Some(v) = r.get_int(&["recording", "mouse_highlight", "ripple_count"]) {
            if (1..=6).contains(&v) {
                let c = v as u32;
                mutations.push(Box::new(move |p| {
                    p.recording.mouse_highlight.ripple_count = c
                }));
            } else {
                r.push_err(
                    &["recording", "mouse_highlight", "ripple_count"],
                    "must be in 1...6",
                );
            }
        }

        // Keystrokes
        if let Some(v) = r.get_float(&["recording", "keystrokes", "font_size"]) {
            if (10.0..=48.0).contains(&v) {
                mutations.push(Box::new(move |p| {
                    p.recording.keystroke_overlay.font_size = v
                }));
            } else {
                r.push_err(
                    &["recording", "keystrokes", "font_size"],
                    "must be in 10...48",
                );
            }
        }
        if let Some(v) = r.get_str(&["recording", "keystrokes", "position"]) {
            match KeystrokeOverlayPosition::from_toml(&v) {
                Some(pos) => mutations.push(Box::new(move |p| {
                    p.recording.keystroke_overlay.position = pos
                })),
                None => r.push_err(
                    &["recording", "keystrokes", "position"],
                    "invalid keystroke overlay position",
                ),
            }
        }
        if let Some(v) = r.get_float(&["recording", "keystrokes", "display_duration"]) {
            if (0.3..=10.0).contains(&v) {
                mutations.push(Box::new(move |p| {
                    p.recording.keystroke_overlay.display_duration = v
                }));
            } else {
                r.push_err(
                    &["recording", "keystrokes", "display_duration"],
                    "must be in 0.3...10",
                );
            }
        }

        // Recording annotation shortcuts
        if let Some(v) = r.get_str(&["recording", "annotation_shortcuts", "modifier"]) {
            match AnnotationShortcutModifier::from_toml(&v) {
                Some(m) => mutations.push(Box::new(move |p| {
                    p.recording.recording_annotation_modifier = m
                })),
                None => r.push_err(
                    &["recording", "annotation_shortcuts", "modifier"],
                    "must be one of: shift, control, option",
                ),
            }
        }
        if let Some(v) = r.get_float(&["recording", "annotation_shortcuts", "hold_duration"]) {
            if (0.1..=5.0).contains(&v) {
                mutations.push(Box::new(move |p| {
                    p.recording.recording_annotation_hold_duration = v
                }));
            } else {
                r.push_err(
                    &["recording", "annotation_shortcuts", "hold_duration"],
                    "must be in 0.1...5",
                );
            }
        }
    }

    fn collect_quick_access(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_bool(&["quick_access", "enabled"]) {
            mutations.push(Box::new(move |p| p.quick_access.enabled = v));
        }
        if let Some(v) = r.get_bool(&["quick_access", "play_sounds"]) {
            mutations.push(Box::new(move |p| p.quick_access.play_sounds = v));
        }
        if let Some(v) = r.get_bool(&["quick_access", "open_in_finder_after_save"]) {
            mutations.push(Box::new(move |p| {
                p.quick_access.open_in_finder_after_save = v
            }));
        }
        if let Some(v) = r.get_str(&["quick_access", "position"]) {
            match QuickAccessPosition::from_toml(&v) {
                Some(pos) => mutations.push(Box::new(move |p| p.quick_access.position = pos)),
                None => r.push_err(
                    &["quick_access", "position"],
                    "quick_access.position is invalid",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["quick_access", "auto_dismiss"]) {
            mutations.push(Box::new(move |p| p.quick_access.auto_dismiss = v));
        }
        if let Some(v) = r.get_float(&["quick_access", "auto_dismiss_delay"]) {
            if (3.0..=30.0).contains(&v) {
                mutations.push(Box::new(move |p| p.quick_access.auto_dismiss_delay = v));
            } else {
                r.push_err(&["quick_access", "auto_dismiss_delay"], "must be in 3...30");
            }
        }
        if let Some(v) = r.get_bool(&["quick_access", "pause_countdown_on_hover"]) {
            mutations.push(Box::new(move |p| {
                p.quick_access.pause_countdown_on_hover = v
            }));
        }
        if let Some(v) = r.get_float(&["quick_access", "overlay_scale"]) {
            if (0.75..=1.5).contains(&v) {
                mutations.push(Box::new(move |p| p.quick_access.overlay_scale = v));
            } else {
                r.push_err(&["quick_access", "overlay_scale"], "must be in 0.75...1.5");
            }
        }
        if let Some(v) = r.get_bool(&["quick_access", "drag_drop"]) {
            mutations.push(Box::new(move |p| p.quick_access.drag_drop = v));
        }
        if let Some(v) = r.get_bool(&["quick_access", "two_finger_swipe_to_dismiss"]) {
            mutations.push(Box::new(move |p| {
                p.quick_access.two_finger_swipe_to_dismiss = v
            }));
        }
        if let Some(v) = r.get_bool(&["quick_access", "swipe_toward_edge_collapses"]) {
            mutations.push(Box::new(move |p| {
                p.quick_access.swipe_toward_edge_collapses = v
            }));
        }
        if let Some(v) = r.get_float(&["quick_access", "swipe_sensitivity"]) {
            if (0.5..=3.0).contains(&v) {
                mutations.push(Box::new(move |p| p.quick_access.swipe_sensitivity = v));
            } else {
                r.push_err(
                    &["quick_access", "swipe_sensitivity"],
                    "must be in 0.5...3.0",
                );
            }
        }
        if let Some(v) = r.get_str(&["quick_access", "trackpad_swipe_mode"]) {
            match QuickAccessTrackpadSwipeMode::from_toml(&v) {
                Some(m) => {
                    mutations.push(Box::new(move |p| p.quick_access.trackpad_swipe_mode = m))
                }
                None => r.push_err(
                    &["quick_access", "trackpad_swipe_mode"],
                    "must be natural or inverted",
                ),
            }
        }
        if let Some(v) = r.get_str(&["quick_access", "pin_zoom_mode"]) {
            match QuickAccessPinZoomMode::from_toml(&v) {
                Some(m) => mutations.push(Box::new(move |p| p.quick_access.pin_zoom_mode = m)),
                None => r.push_err(
                    &["quick_access", "pin_zoom_mode"],
                    "must be fixedViewport or windowFollowsImage",
                ),
            }
        }
        if let Some(v) = r.get_str(&["quick_access", "swipe_left_action"]) {
            if v == "none" {
                mutations.push(Box::new(|p| p.quick_access.swipe_left_action = None));
            } else if let Some(act) = QuickAccessActionKind::from_toml(&v) {
                mutations.push(Box::new(move |p| {
                    p.quick_access.swipe_left_action = Some(act)
                }));
            } else {
                r.push_err(
                    &["quick_access", "swipe_left_action"],
                    "quick_access.swipe_left_action is invalid",
                );
            }
        }
        if let Some(v) = r.get_str(&["quick_access", "swipe_right_action"]) {
            if v == "none" {
                mutations.push(Box::new(|p| p.quick_access.swipe_right_action = None));
            } else if let Some(act) = QuickAccessActionKind::from_toml(&v) {
                mutations.push(Box::new(move |p| {
                    p.quick_access.swipe_right_action = Some(act)
                }));
            } else {
                r.push_err(
                    &["quick_access", "swipe_right_action"],
                    "quick_access.swipe_right_action is invalid",
                );
            }
        }
        if let Some(v) = r.get_bool(&["quick_access", "hide_card_when_window_open"]) {
            mutations.push(Box::new(move |p| {
                p.quick_access.hide_card_when_window_open = v
            }));
        }
        if let Some(v) = r.get_str(&["quick_access", "animation_style"]) {
            match QuickAccessAnimationStyle::from_toml(&v) {
                Some(s) => mutations.push(Box::new(move |p| p.quick_access.animation_style = s)),
                None => r.push_err(
                    &["quick_access", "animation_style"],
                    "must be slide or scale",
                ),
            }
        }
        if let Some(arr) = r.get_str_array(&["quick_access", "actions_order"]) {
            let parsed: Vec<QuickAccessActionKind> = arr
                .iter()
                .filter_map(|s| QuickAccessActionKind::from_toml(s))
                .collect();
            mutations.push(Box::new(move |p| {
                let mut seen = BTreeSet::new();
                let mut out = Vec::new();
                for a in parsed {
                    if seen.insert(a) {
                        out.push(a);
                    }
                }
                for a in QuickAccessActionKind::ALL {
                    if seen.insert(a) {
                        out.push(a);
                    }
                }
                p.quick_access.actions_order = out;
            }));
        }
        if let Some(arr) = r.get_str_array(&["quick_access", "enabled_actions"]) {
            let enabled: BTreeSet<QuickAccessActionKind> = arr
                .iter()
                .filter_map(|s| QuickAccessActionKind::from_toml(s))
                .collect();
            mutations.push(Box::new(move |p| p.quick_access.enabled_actions = enabled));
        }

        let mut slot_updates: BTreeMap<QuickAccessActionSlot, QuickAccessActionKind> =
            BTreeMap::new();
        let mut saw_slot = false;
        for slot in QuickAccessActionSlot::ALL {
            let key = slot.config_key();
            if let Some(raw) = r.get_str(&["quick_access", "slots", key]) {
                saw_slot = true;
                if raw.is_empty() {
                    continue;
                }
                match QuickAccessActionKind::from_toml(&raw) {
                    Some(act) => {
                        slot_updates.insert(slot, act);
                    }
                    None => r.push_err(
                        &["quick_access", "slots", key],
                        "is not a known Quick Access action",
                    ),
                }
            }
        }
        if saw_slot {
            mutations.push(Box::new(move |p| {
                p.quick_access.slot_assignments = slot_updates
            }));
        }
    }

    fn collect_history(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_bool(&["history", "enabled"]) {
            mutations.push(Box::new(move |p| p.history.enabled = v));
        }
        if let Some(v) = r.get_int(&["history", "retention_days"]) {
            if (0..=90).contains(&v) {
                let d = v as u32;
                mutations.push(Box::new(move |p| p.history.retention_days = d));
            } else {
                r.push_err(&["history", "retention_days"], "must be in 0...90");
            }
        }
        if let Some(v) = r.get_int(&["history", "max_count"]) {
            if (0..=1000).contains(&v) {
                let c = v as u32;
                mutations.push(Box::new(move |p| p.history.max_count = c));
            } else {
                r.push_err(&["history", "max_count"], "must be in 0...1000");
            }
        }
        if let Some(v) = r.get_str(&["history", "background_style"]) {
            match HistoryBackgroundStyle::from_toml(&v) {
                Some(s) => mutations.push(Box::new(move |p| p.history.background_style = s)),
                None => r.push_err(
                    &["history", "background_style"],
                    "must be one of: hud, solid",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["history", "open_on_launch"]) {
            mutations.push(Box::new(move |p| p.history.open_on_launch = v));
        }
        if let Some(v) = r.get_bool(&["history", "floating", "enabled"]) {
            mutations.push(Box::new(move |p| p.history.floating_enabled = v));
        }
        if let Some(v) = r.get_str(&["history", "floating", "position"]) {
            match HistoryPanelPosition::from_toml(&v) {
                Some(pos) => mutations.push(Box::new(move |p| p.history.floating_position = pos)),
                None => r.push_err(
                    &["history", "floating", "position"],
                    "must be one of: topCenter, bottomCenter, center",
                ),
            }
        }
        if let Some(v) = r.get_str(&["history", "floating", "default_filter"]) {
            if v == "all" {
                mutations.push(Box::new(|p| p.history.default_filter = None));
            } else if let Some(ft) = CaptureHistoryType::from_toml(&v) {
                mutations.push(Box::new(move |p| p.history.default_filter = Some(ft)));
            } else {
                r.push_err(
                    &["history", "floating", "default_filter"],
                    "history.floating.default_filter is invalid",
                );
            }
        }
        if let Some(v) = r.get_int(&["history", "floating", "max_displayed_items"]) {
            if (3..=20).contains(&v) {
                let n = v as u32;
                mutations.push(Box::new(move |p| {
                    p.history.floating_max_displayed_items = n
                }));
            } else {
                r.push_err(
                    &["history", "floating", "max_displayed_items"],
                    "must be in 3...20",
                );
            }
        }
        if let Some(v) = r.get_float(&["history", "floating", "scale"]) {
            if (0.8..=1.4).contains(&v) {
                mutations.push(Box::new(move |p| p.history.floating_scale = v));
            } else {
                r.push_err(&["history", "floating", "scale"], "must be in 0.8...1.4");
            }
        }
        if let Some(v) = r.get_int(&["history", "floating", "auto_clear_days"]) {
            if (0..=365).contains(&v) {
                let d = v as u32;
                mutations.push(Box::new(move |p| p.history.floating_auto_clear_days = d));
            } else {
                r.push_err(
                    &["history", "floating", "auto_clear_days"],
                    "must be in 0...365",
                );
            }
        }
    }

    fn collect_cloud(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_str(&["cloud", "provider"]) {
            match CloudProviderType::from_toml(&v) {
                Some(pt) => mutations.push(Box::new(move |p| p.cloud.provider = pt)),
                None => r.push_err(&["cloud", "provider"], "invalid cloud provider"),
            }
        }
        if let Some(v) = r.get_str(&["cloud", "bucket"]) {
            mutations.push(Box::new(move |p| p.cloud.bucket = v));
        }
        if let Some(v) = r.get_str(&["cloud", "folder_name"]) {
            mutations.push(Box::new(move |p| p.cloud.google_drive_folder = v));
        }
        if let Some(v) = r.get_str(&["cloud", "region"]) {
            mutations.push(Box::new(move |p| p.cloud.region = v));
        }
        if let Some(v) = r.get_str(&["cloud", "endpoint"]) {
            mutations.push(Box::new(move |p| p.cloud.endpoint = v));
        }
        if let Some(v) = r.get_str(&["cloud", "custom_domain"]) {
            mutations.push(Box::new(move |p| p.cloud.custom_domain = v));
        }
        if let Some(v) = r.get_str(&["cloud", "expire_time"]) {
            match CloudExpireTime::from_toml(&v) {
                Some(et) => mutations.push(Box::new(move |p| p.cloud.expire_time = et)),
                None => r.push_err(&["cloud", "expire_time"], "invalid cloud expire_time"),
            }
        }
        if let Some(v) = r.get_str(&["cloud", "share_link_style"]) {
            match CloudShareLinkStyle::from_toml(&v) {
                Some(st) => mutations.push(Box::new(move |p| p.cloud.share_link_style = st)),
                None => r.push_err(
                    &["cloud", "share_link_style"],
                    "must be descriptive or short",
                ),
            }
        }
        if let Some(v) = r.get_str(&["cloud", "uploads_window_position"]) {
            match CloudUploadFloatingPosition::from_toml(&v) {
                Some(pos) => {
                    mutations.push(Box::new(move |p| p.cloud.uploads_floating_position = pos))
                }
                None => r.push_err(
                    &["cloud", "uploads_window_position"],
                    "must be top, center, or bottom",
                ),
            }
        }
        if let Some(v) = r.get_str(&["cloud", "custom_uploader"]) {
            if v.is_empty() {
                mutations.push(Box::new(|p| p.cloud.custom_uploader_id = None));
            } else if let Ok(uuid) = Uuid::parse_str(&v) {
                mutations.push(Box::new(move |p| p.cloud.custom_uploader_id = Some(uuid)));
            }
        }
    }

    fn collect_annotate(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_str(&["annotate", "clipboard_image_open_behavior"]) {
            match AnnotateClipboardImageBehavior::from_toml(&v) {
                Some(b) => mutations.push(Box::new(move |p| {
                    p.annotate.clipboard_image_open_behavior = b
                })),
                None => r.push_err(
                    &["annotate", "clipboard_image_open_behavior"],
                    "must be ask, loadAutomatically, or doNothing",
                ),
            }
        }
        if let Some(v) = r.get_str(&["annotate", "default_tool"]) {
            match AnnotationToolType::from_raw(&v) {
                Some(tool) if tool.is_inline_annotate_tool() => {
                    mutations.push(Box::new(move |p| p.annotate.default_tool = tool))
                }
                _ => r.push_err(
                    &["annotate", "default_tool"],
                    "invalid inline annotate tool",
                ),
            }
        }
        if let Some(v) = r.get_bool(&["annotate", "remember_last_tool"]) {
            mutations.push(Box::new(move |p| p.annotate.remember_last_tool = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "close_after_drag"]) {
            mutations.push(Box::new(move |p| p.annotate.close_after_drag = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "bring_forward_after_drag"]) {
            mutations.push(Box::new(move |p| p.annotate.bring_forward_after_drag = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "quick_properties_sync"]) {
            mutations.push(Box::new(move |p| p.annotate.quick_properties_sync = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "combine_save_as_edit"]) {
            mutations.push(Box::new(move |p| p.annotate.combine_save_as_edit = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "auto_expand_canvas"]) {
            mutations.push(Box::new(move |p| p.annotate.auto_expand_canvas = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "crop_snap_to_edges"]) {
            mutations.push(Box::new(move |p| p.annotate.crop_snap_to_edges = v));
        }
        if let Some(v) = r.get_bool(&["annotate", "highlighter_text_snapping"]) {
            mutations.push(Box::new(move |p| p.annotate.highlighter_text_snapping = v));
        }
        if let Some(v) = r.get_str(&["annotate", "measure_unit"]) {
            match MeasureUnit::from_toml(&v) {
                Some(u) => mutations.push(Box::new(move |p| p.annotate.measure_unit = u)),
                None => r.push_err(&["annotate", "measure_unit"], "must be points or pixels"),
            }
        }
        if let Some(v) = r.get_str(&["annotate", "measure_axis"]) {
            match MeasureAxis::from_toml(&v) {
                Some(ax) => mutations.push(Box::new(move |p| p.annotate.measure_axis = ax)),
                None => r.push_err(
                    &["annotate", "measure_axis"],
                    "must be both, horizontal, or vertical",
                ),
            }
        }

        // Annotate AI
        if let Some(v) = r.get_str(&["annotate", "ai", "provider"]) {
            let canonical = Self::canonicalize_ai_provider(&v);
            mutations.push(Box::new(move |p| p.annotate.ai_provider = canonical));
        }
        if let Some(v) = r.get_bool(&["annotate", "ai", "send_image"]) {
            mutations.push(Box::new(move |p| p.annotate.ai_send_image = v));
        }
        if let Some(v) = r.get_float(&["annotate", "ai", "cli_timeout"]) {
            if (30.0..=1800.0).contains(&v) {
                mutations.push(Box::new(move |p| p.annotate.ai_cli_timeout = v));
            } else {
                r.push_err(&["annotate", "ai", "cli_timeout"], "must be in 30...1800");
            }
        }
        for cli in ["claude", "codex", "opencode"] {
            let model_key = format!("{cli}_model");
            if let Some(v) = r.get_str(&["annotate", "ai", &model_key]) {
                let trimmed = v.trim().to_string();
                let cli_owned = cli.to_string();
                mutations.push(Box::new(move |p| {
                    if trimmed.is_empty() {
                        p.annotate.ai_cli_models.remove(&cli_owned);
                    } else {
                        p.annotate.ai_cli_models.insert(cli_owned, trimmed);
                    }
                }));
            }
            let effort_key = format!("{cli}_effort");
            if let Some(v) = r.get_str(&["annotate", "ai", &effort_key]) {
                let trimmed = v.trim().to_ascii_lowercase();
                let cli_owned = cli.to_string();
                mutations.push(Box::new(move |p| {
                    if trimmed.is_empty() {
                        p.annotate.ai_cli_efforts.remove(&cli_owned);
                    } else {
                        p.annotate.ai_cli_efforts.insert(cli_owned, trimmed);
                    }
                }));
            }
        }
    }

    fn canonicalize_ai_provider(raw: &str) -> String {
        let trimmed = raw.trim();
        if matches!(
            trimmed,
            "automatic" | "apple" | "cli:claude" | "cli:codex" | "cli:opencode"
        ) {
            return trimmed.to_string();
        }
        if let Some(id_str) = trimmed.strip_prefix("endpoint:")
            && let Ok(id) = Uuid::parse_str(id_str)
        {
            return format!("endpoint:{}", id.hyphenated());
        }
        "automatic".to_string()
    }

    fn collect_shortcuts(r: &mut TomlReader<'_>, mutations: &mut Vec<MutationFn>) {
        if let Some(v) = r.get_bool(&["shortcuts", "enabled"]) {
            mutations.push(Box::new(move |p| p.shortcuts.enabled = v));
        }

        for kind in GlobalShortcutKind::ALL {
            let ck = kind.config_key();
            let key = r.get_str(&["shortcuts", "global", ck, "key"]);
            let mods = r.get_str_array(&["shortcuts", "global", ck, "modifiers"]);
            let enabled = r.get_bool(&["shortcuts", "global", ck, "enabled"]);

            if key.is_none() && mods.is_none() && enabled.is_none() {
                continue;
            }
            if key.is_none() && mods.is_some() {
                r.push_err(&["shortcuts", "global", ck, "modifiers"], "requires key");
                continue;
            }
            if let Some(ref k) = key {
                if k.is_empty() {
                    mutations.push(Box::new(move |p| {
                        p.shortcuts.set_global_shortcut(kind, None);
                        p.shortcuts.set_global_enabled(kind, false);
                    }));
                    continue;
                }
                match ShortcutConfig::from_toml(k, mods.as_deref().unwrap_or(&[]), true) {
                    Ok(sc) => {
                        mutations.push(Box::new(move |p| {
                            p.shortcuts.set_global_shortcut(kind, Some(sc))
                        }));
                    }
                    Err(msg) => {
                        r.push_err(&["shortcuts", "global", ck], msg);
                        continue;
                    }
                }
            }
            if let Some(en) = enabled {
                mutations.push(Box::new(move |p| p.shortcuts.set_global_enabled(kind, en)));
            }
        }

        for kind in OverlayShortcutKind::ALL {
            let section_key = match kind {
                OverlayShortcutKind::ApplicationCapture => "area_application_capture",
                OverlayShortcutKind::ApplicationRecording => "recording_application_capture",
            };
            let enabled = r.get_bool(&["shortcuts", "overlay", section_key, "enabled"]);
            let key = r.get_str(&["shortcuts", "overlay", section_key, "key"]);
            let mods = r.get_str_array(&["shortcuts", "overlay", section_key, "modifiers"]);
            if enabled.is_none() && key.is_none() && mods.is_none() {
                continue;
            }
            if enabled == Some(false) || key.as_deref() == Some("") {
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_overlay_shortcut(kind, None)
                }));
                continue;
            }
            if key.is_none() && mods.is_some() {
                r.push_err(
                    &["shortcuts", "overlay", section_key, "modifiers"],
                    "requires key",
                );
                continue;
            }
            if let Some(k) = key {
                match ShortcutConfig::from_toml(&k, mods.as_deref().unwrap_or(&[]), false) {
                    Ok(sc) => mutations.push(Box::new(move |p| {
                        p.shortcuts.set_overlay_shortcut(kind, Some(sc))
                    })),
                    Err(msg) => r.push_err(&["shortcuts", "overlay", section_key], msg),
                }
            }
        }

        // Quick Access edit_latest_capture
        {
            let path_prefix = ["shortcuts", "quick_access", "edit_latest_capture"];
            let enabled = r.get_bool(&[path_prefix[0], path_prefix[1], path_prefix[2], "enabled"]);
            let key = r.get_str(&[path_prefix[0], path_prefix[1], path_prefix[2], "key"]);
            let mods =
                r.get_str_array(&[path_prefix[0], path_prefix[1], path_prefix[2], "modifiers"]);
            if enabled.is_some() || key.is_some() || mods.is_some() {
                if enabled == Some(false) || key.as_deref() == Some("") {
                    mutations.push(Box::new(|p| {
                        p.quick_access.open_editor_shortcut_enabled = false;
                        p.quick_access.open_editor_shortcut = None;
                    }));
                } else {
                    if let Some(en) = enabled {
                        mutations.push(Box::new(move |p| {
                            p.quick_access.open_editor_shortcut_enabled = en
                        }));
                    }
                    if let Some(k) = key {
                        match ShortcutConfig::from_toml(&k, mods.as_deref().unwrap_or(&[]), true) {
                            Ok(sc) => mutations.push(Box::new(move |p| {
                                p.quick_access.open_editor_shortcut = Some(sc)
                            })),
                            Err(msg) => r.push_err(&path_prefix, msg),
                        }
                    }
                }
            }
        }

        // Quick Access card_actions
        if let Some(master) = r.get_bool(&["shortcuts", "quick_access", "card_actions", "enabled"])
        {
            mutations.push(Box::new(move |p| {
                p.shortcuts.quick_access_card_actions_enabled = master
            }));
        }
        for action in QuickAccessActionKind::ALL {
            let ck = action.config_key();
            let enabled = r.get_bool(&["shortcuts", "quick_access", "card_actions", ck, "enabled"]);
            let key = r.get_str(&["shortcuts", "quick_access", "card_actions", ck, "key"]);
            let mods =
                r.get_str_array(&["shortcuts", "quick_access", "card_actions", ck, "modifiers"]);
            if enabled.is_none() && key.is_none() && mods.is_none() {
                continue;
            }
            if let Some(en) = enabled {
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_quick_access_card_enabled(action, en)
                }));
            }
            let Some(k) = key else {
                if mods.is_some() {
                    r.push_err(
                        &["shortcuts", "quick_access", "card_actions", ck, "modifiers"],
                        "requires key",
                    );
                }
                continue;
            };
            if k.is_empty() {
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_quick_access_card_shortcut(action, None)
                }));
                continue;
            }
            match ShortcutConfig::from_toml(&k, mods.as_deref().unwrap_or(&[]), true) {
                Ok(sc) => {
                    if sc.modifiers.contains(ModifierMask::FN)
                        || !sc.modifiers.has_primary_modifier()
                    {
                        r.push_err(
                            &["shortcuts", "quick_access", "card_actions", ck],
                            "Quick Access card actions require Super, Alt, or Control and reject Fn",
                        );
                    } else {
                        mutations.push(Box::new(move |p| {
                            p.shortcuts.set_quick_access_card_shortcut(action, Some(sc))
                        }));
                    }
                }
                Err(msg) => r.push_err(&["shortcuts", "quick_access", "card_actions", ck], msg),
            }
        }

        // Annotate tools
        let disabled_tools: Option<BTreeSet<AnnotationToolType>> = r
            .get_str_array(&["shortcuts", "annotate_tools", "disabled"])
            .map(|arr| {
                let mut set = BTreeSet::new();
                for raw in arr {
                    match AnnotationToolType::from_raw(&raw) {
                        Some(t) if t.is_configurable() => {
                            set.insert(t);
                        }
                        _ => r.push_err(
                            &["shortcuts", "annotate_tools", "disabled"],
                            format!("contains unknown tool {raw}"),
                        ),
                    }
                }
                set
            });
        for tool in AnnotationToolType::CONFIGURABLE_TOOLS {
            let rv = tool.raw_value();
            if let Some(k) = r.get_str(&["shortcuts", "annotate_tools", rv]) {
                if k.is_empty() {
                    mutations.push(Box::new(move |p| {
                        p.shortcuts.set_annotate_tool_key(tool, None)
                    }));
                } else {
                    let norm = k.trim().to_ascii_lowercase();
                    let mut chars = norm.chars();
                    let ch_opt = chars.next();
                    let extra = chars.next();
                    match (ch_opt, extra) {
                        (Some(ch), None) if ch.is_alphanumeric() || ch.is_ascii_punctuation() => {
                            mutations.push(Box::new(move |p| {
                                p.shortcuts.set_annotate_tool_key(tool, Some(ch))
                            }));
                        }
                        _ => r.push_err(
                            &["shortcuts", "annotate_tools", rv],
                            "must be a single letter, number, or special character",
                        ),
                    }
                }
            }
            if let Some(ref set) = disabled_tools {
                let enabled = !set.contains(&tool);
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_annotate_tool_enabled(tool, enabled)
                }));
            }
        }

        // Annotate actions
        let disabled_actions: Option<BTreeSet<AnnotateActionShortcutKind>> = r
            .get_str_array(&["shortcuts", "annotate_actions", "disabled"])
            .map(|arr| {
                let mut set = BTreeSet::new();
                for raw in arr {
                    match AnnotateActionShortcutKind::from_raw(&raw) {
                        Some(k) => {
                            set.insert(k);
                        }
                        None => r.push_err(
                            &["shortcuts", "annotate_actions", "disabled"],
                            format!("contains unknown action {raw}"),
                        ),
                    }
                }
                set
            });
        for kind in AnnotateActionShortcutKind::ALL {
            let ck = kind.config_key();
            let key = r.get_str(&["shortcuts", "annotate_actions", ck, "key"]);
            let mods = r.get_str_array(&["shortcuts", "annotate_actions", ck, "modifiers"]);
            let explicit_enabled = r.get_bool(&["shortcuts", "annotate_actions", ck, "enabled"]);
            if key.is_none()
                && mods.is_none()
                && explicit_enabled.is_none()
                && disabled_actions.is_none()
            {
                continue;
            }
            if key.is_none() && mods.is_some() {
                r.push_err(
                    &["shortcuts", "annotate_actions", ck, "modifiers"],
                    "requires key",
                );
                continue;
            }
            if let Some(ref k) = key {
                if k.is_empty() {
                    let en = explicit_enabled.unwrap_or_else(|| {
                        disabled_actions
                            .as_ref()
                            .map(|s| !s.contains(&kind))
                            .unwrap_or(false)
                    });
                    mutations.push(Box::new(move |p| {
                        p.shortcuts.set_annotate_action_shortcut(kind, None);
                        p.shortcuts.set_annotate_action_enabled(kind, en);
                    }));
                    continue;
                }
                match ShortcutConfig::from_toml(k, mods.as_deref().unwrap_or(&[]), true) {
                    Ok(sc) => {
                        mutations.push(Box::new(move |p| {
                            p.shortcuts.set_annotate_action_shortcut(kind, Some(sc))
                        }));
                    }
                    Err(msg) => {
                        r.push_err(&["shortcuts", "annotate_actions", ck], msg);
                        continue;
                    }
                }
            }
            if explicit_enabled.is_some() || disabled_actions.is_some() {
                let en = explicit_enabled.unwrap_or_else(|| {
                    !disabled_actions
                        .as_ref()
                        .map(|s| s.contains(&kind))
                        .unwrap_or(false)
                });
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_annotate_action_enabled(kind, en)
                }));
            }
        }

        // Video Editor actions
        for kind in VideoEditorActionShortcutKind::ALL {
            let ck = kind.config_key();
            let key = r.get_str(&["shortcuts", "video_editor", ck, "key"]);
            let mods = r.get_str_array(&["shortcuts", "video_editor", ck, "modifiers"]);
            let enabled = r.get_bool(&["shortcuts", "video_editor", ck, "enabled"]);
            if key.is_none() && mods.is_none() && enabled.is_none() {
                continue;
            }
            if key.is_none() && mods.is_some() {
                r.push_err(
                    &["shortcuts", "video_editor", ck, "modifiers"],
                    "requires key",
                );
                continue;
            }
            if let Some(ref k) = key {
                if k.is_empty() {
                    mutations.push(Box::new(move |p| {
                        p.shortcuts.set_video_editor_shortcut(kind, None);
                    }));
                } else {
                    match ShortcutConfig::from_toml(k, mods.as_deref().unwrap_or(&[]), true) {
                        Ok(sc) => {
                            if is_reserved_video_editor_combo(&sc) {
                                r.push_err(
                                    &["shortcuts", "video_editor", ck],
                                    "uses a shortcut reserved by the Video Editor",
                                );
                                continue;
                            }
                            mutations.push(Box::new(move |p| {
                                p.shortcuts.set_video_editor_shortcut(kind, Some(sc));
                            }));
                        }
                        Err(msg) => {
                            r.push_err(&["shortcuts", "video_editor", ck], msg);
                            continue;
                        }
                    }
                }
            }
            if let Some(en) = enabled {
                mutations.push(Box::new(move |p| {
                    p.shortcuts.set_video_editor_enabled(kind, en);
                }));
            }
        }
    }

    fn collect_automations(r: &mut TomlReader<'_>) -> Option<serde_json::Value> {
        let val = r.value(&["automations"])?;
        let Some(table) = val.as_table() else {
            r.push_warn("automations section is not a table; ignored");
            return None;
        };
        let mut out = serde_json::Map::new();
        for (id, entry) in table {
            let Some(entry_tbl) = entry.as_table() else {
                r.push_warn(format!("automations.{id} is not a table; skipped"));
                continue;
            };
            // Validate shortcut_modifiers if present without failing import (automations warn-only).
            if let Some(mods_val) = entry_tbl.get("shortcut_modifiers")
                && let Some(arr) = mods_val.as_array()
            {
                let strs: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect();
                if parse_toml_modifiers(&strs).is_err() {
                    r.push_warn(format!(
                        "automations.{id}.shortcut_modifiers has unknown modifier"
                    ));
                }
            }
            if let Ok(json_val) = serde_json::to_value(entry_tbl) {
                out.insert(id.clone(), json_val);
            }
        }
        Some(serde_json::Value::Object(out))
    }
}

// =============================================================================
// ConfigurationSyncCoordinator
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoImportStatus {
    Applied,
    Failed,
    SkippedMissingFile,
    SkippedPermissionRequired,
    SkippedUnchanged,
}

#[derive(Debug, Clone)]
pub struct AutoImportResult {
    pub status: AutoImportStatus,
    pub file_path: PathBuf,
    pub applied_change_count: usize,
    pub warnings: Vec<String>,
    pub errors: Vec<ConfigError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    AlreadyCurrent,
    Synced,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncResult {
    pub status: SyncStatus,
    pub file_path: PathBuf,
    pub observed_file_signature: Option<String>,
    pub exported_settings_signature: String,
}

#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub applied_change_count: usize,
    pub warnings: Vec<String>,
    pub file_path: PathBuf,
}

/// Manages SHA-256 signature tracking, startup auto-import of external edits,
/// conflict-safe background sync, and default restoration for `config.toml`.
pub struct ConfigurationSyncCoordinator {
    config_path: PathBuf,
}

impl ConfigurationSyncCoordinator {
    pub fn new(paths: &SnapshottyPaths) -> Self {
        Self {
            config_path: paths.config_toml(),
        }
    }

    pub fn from_path(config_path: PathBuf) -> Self {
        Self { config_path }
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn content_signature(source: &str) -> String {
        let digest = Sha256::digest(source.as_bytes());
        let mut hex = String::with_capacity(digest.len() * 2);
        for b in digest {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    /// Startup auto-import: applies external edits to `config.toml` if its SHA-256 signature
    /// differs from `prefs.config_last_applied_signature`. Leaves store untouched on error.
    pub fn startup_auto_import(
        &self,
        store: &PreferencesStore,
        automations: &mut serde_json::Value,
    ) -> Result<AutoImportResult> {
        if !self.config_path.exists() {
            return Ok(AutoImportResult {
                status: AutoImportStatus::SkippedMissingFile,
                file_path: self.config_path.clone(),
                applied_change_count: 0,
                warnings: Vec::new(),
                errors: Vec::new(),
            });
        }

        let source = fs::read_to_string(&self.config_path)
            .with_context(|| format!("Failed to read {}", self.config_path.display()))?;
        let signature = Self::content_signature(&source);
        let current_prefs = store.get();

        if current_prefs.config_last_applied_signature.as_deref() == Some(signature.as_str()) {
            return Ok(AutoImportResult {
                status: AutoImportStatus::SkippedUnchanged,
                file_path: self.config_path.clone(),
                applied_change_count: 0,
                warnings: Vec::new(),
                errors: Vec::new(),
            });
        }

        match ConfigurationImporter::parse_and_validate(&source) {
            Ok(mut validated) => {
                let warnings = std::mem::take(&mut validated.warnings);
                let parsed_autos = validated.automations.take();
                let count = store.update(|prefs| {
                    let n = validated.apply_to(prefs);
                    prefs.config_last_applied_signature = Some(signature.clone());
                    n
                })?;
                if let Some(new_autos) = parsed_autos {
                    *automations = new_autos;
                }
                Ok(AutoImportResult {
                    status: AutoImportStatus::Applied,
                    file_path: self.config_path.clone(),
                    applied_change_count: count,
                    warnings,
                    errors: Vec::new(),
                })
            }
            Err(errors) => Ok(AutoImportResult {
                status: AutoImportStatus::Failed,
                file_path: self.config_path.clone(),
                applied_change_count: 0,
                warnings: Vec::new(),
                errors,
            }),
        }
    }

    /// Background / safe sync: updates `config.toml` only if it does not exist, already matches,
    /// or its SHA-256 matches `last_applied_signature`. Refuses to overwrite unapplied external edits.
    pub fn sync_if_safe(
        &self,
        store: &PreferencesStore,
        automations: &serde_json::Value,
    ) -> Result<SyncResult> {
        let exported = ConfigurationExporter::export(&store.get(), automations);
        self.sync_exported(store, exported)
    }

    /// [`Self::sync_if_safe`] with the automations section supplied as finished TOML.
    pub fn sync_if_safe_with_automations_toml(
        &self,
        store: &PreferencesStore,
        automations_toml: &str,
    ) -> Result<SyncResult> {
        let exported =
            ConfigurationExporter::export_with_automations_toml(&store.get(), automations_toml);
        self.sync_exported(store, exported)
    }

    fn sync_exported(&self, store: &PreferencesStore, exported: String) -> Result<SyncResult> {
        let prefs = store.get();
        let exported_sig = Self::content_signature(&exported);

        if !self.config_path.exists() {
            Self::write_atomic(&self.config_path, &exported)?;
            store.update(|p| p.config_last_applied_signature = Some(exported_sig.clone()))?;
            return Ok(SyncResult {
                status: SyncStatus::Synced,
                file_path: self.config_path.clone(),
                observed_file_signature: None,
                exported_settings_signature: exported_sig,
            });
        }

        let file_source = fs::read_to_string(&self.config_path)
            .with_context(|| format!("Failed to read {}", self.config_path.display()))?;
        let file_sig = Self::content_signature(&file_source);

        if file_source == exported {
            if prefs.config_last_applied_signature.as_deref() != Some(file_sig.as_str()) {
                store.update(|p| p.config_last_applied_signature = Some(file_sig.clone()))?;
            }
            return Ok(SyncResult {
                status: SyncStatus::AlreadyCurrent,
                file_path: self.config_path.clone(),
                observed_file_signature: Some(file_sig),
                exported_settings_signature: exported_sig,
            });
        }

        if prefs.config_last_applied_signature.as_deref() == Some(file_sig.as_str()) {
            Self::write_atomic(&self.config_path, &exported)?;
            store.update(|p| p.config_last_applied_signature = Some(exported_sig.clone()))?;
            return Ok(SyncResult {
                status: SyncStatus::Synced,
                file_path: self.config_path.clone(),
                observed_file_signature: Some(file_sig),
                exported_settings_signature: exported_sig,
            });
        }

        Ok(SyncResult {
            status: SyncStatus::Conflict,
            file_path: self.config_path.clone(),
            observed_file_signature: Some(file_sig),
            exported_settings_signature: exported_sig,
        })
    }

    /// Confirms overwriting an unapplied external edit, provided the file has not changed
    /// again since `expected_file_signature` was observed.
    pub fn force_sync_after_confirmation(
        &self,
        store: &PreferencesStore,
        automations: &serde_json::Value,
        expected_file_signature: Option<&str>,
    ) -> Result<PathBuf> {
        if let Some(expected) = expected_file_signature {
            if !self.config_path.exists() {
                return Err(anyhow!(
                    "config.toml changed (missing) since conflict confirmation"
                ));
            }
            let current_file = fs::read_to_string(&self.config_path)?;
            let current_sig = Self::content_signature(&current_file);
            if current_sig != expected {
                return Err(anyhow!(
                    "config.toml changed again since confirmation; review and retry"
                ));
            }
        }

        let exported = ConfigurationExporter::export(&store.get(), automations);
        self.write_exported(store, &exported)
    }

    /// [`Self::force_sync_after_confirmation`] with the automations section supplied as finished
    /// TOML, for callers that render it with the automations codec.
    pub fn force_sync_with_automations_toml(
        &self,
        store: &PreferencesStore,
        automations_toml: &str,
        expected_file_signature: Option<&str>,
    ) -> Result<PathBuf> {
        if let Some(expected) = expected_file_signature {
            if !self.config_path.exists() {
                return Err(anyhow!(
                    "config.toml changed (missing) since conflict confirmation"
                ));
            }
            let current = Self::content_signature(&fs::read_to_string(&self.config_path)?);
            if current != expected {
                return Err(anyhow!(
                    "config.toml changed again since confirmation; review and retry"
                ));
            }
        }
        let exported =
            ConfigurationExporter::export_with_automations_toml(&store.get(), automations_toml);
        self.write_exported(store, &exported)
    }

    fn write_exported(&self, store: &PreferencesStore, exported: &str) -> Result<PathBuf> {
        let exported_sig = Self::content_signature(exported);
        Self::write_atomic(&self.config_path, exported)?;
        store.update(|p| p.config_last_applied_signature = Some(exported_sig))?;
        Ok(self.config_path.clone())
    }

    /// Returns every preference to its default (keeping the approved CLI callers) and rewrites
    /// `config.toml`. Unlike [`Self::restore_defaults`] it leaves automations alone: the caller
    /// passes the current automations section, which is written back unchanged.
    pub fn reset_preferences_with_automations_toml(
        &self,
        store: &PreferencesStore,
        automations_toml: &str,
    ) -> Result<()> {
        let mut defaults = Preferences {
            cli_approved_callers: store.get().cli_approved_callers,
            ..Default::default()
        };
        let exported =
            ConfigurationExporter::export_with_automations_toml(&defaults, automations_toml);
        defaults.config_last_applied_signature = Some(Self::content_signature(&exported));
        Self::write_atomic(&self.config_path, &exported)?;
        store.replace(defaults)?;
        Ok(())
    }

    /// Explicit import: validates all-or-nothing, replaces managed `config.toml`, applies to
    /// `PreferencesStore`, and updates `last_applied_signature`.
    pub fn import_and_replace(
        &self,
        store: &PreferencesStore,
        automations: &mut serde_json::Value,
        toml_str: &str,
    ) -> std::result::Result<ImportOutcome, Vec<ConfigError>> {
        let mut validated = ConfigurationImporter::parse_and_validate(toml_str)?;
        let warnings = std::mem::take(&mut validated.warnings);
        let parsed_autos = validated.automations.take();

        if let Err(e) = Self::write_atomic(&self.config_path, toml_str) {
            return Err(vec![ConfigError::new(
                "",
                format!("Failed to write config.toml: {e}"),
            )]);
        }

        let sig = Self::content_signature(toml_str);
        let applied_change_count = match store.update(|prefs| {
            let n = validated.apply_to(prefs);
            prefs.config_last_applied_signature = Some(sig);
            n
        }) {
            Ok(n) => n,
            Err(e) => {
                return Err(vec![ConfigError::new(
                    "",
                    format!("Failed to persist preferences: {e}"),
                )]);
            }
        };
        if let Some(new_autos) = parsed_autos {
            *automations = new_autos;
        }
        Ok(ImportOutcome {
            applied_change_count,
            warnings,
            file_path: self.config_path.clone(),
        })
    }

    /// Restores default preferences, clears automations, writes default `config.toml`,
    /// and records its signature.
    pub fn restore_defaults(
        &self,
        store: &PreferencesStore,
        automations: &mut serde_json::Value,
    ) -> Result<ImportOutcome> {
        let mut defaults = Preferences {
            cli_approved_callers: store.get().cli_approved_callers,
            ..Default::default()
        };
        let empty_autos = serde_json::json!({});
        let default_toml = ConfigurationExporter::export(&defaults, &empty_autos);
        let sig = Self::content_signature(&default_toml);
        defaults.config_last_applied_signature = Some(sig);

        Self::write_atomic(&self.config_path, &default_toml)?;
        store.replace(defaults)?;
        *automations = empty_autos;

        Ok(ImportOutcome {
            applied_change_count: 1,
            warnings: Vec::new(),
            file_path: self.config_path.clone(),
        })
    }

    fn write_atomic(path: &Path, content: &str) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("Config path has no parent"))?;
        fs::create_dir_all(parent)?;

        let tmp_path = parent.join(format!(".config.toml.tmp.{}", Uuid::new_v4()));
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(dir: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(dir.join("config"), dir.join("data"), dir.join("state"))
    }

    #[test]
    fn export_import_round_trip_and_exclusion_of_sensitive_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let mut prefs = Preferences::with_paths(&paths);
        prefs.general.language = AppLanguage::Vi;
        prefs.updates.channel = UpdateChannel::Beta;
        prefs.capture.screenshot_format = ImageFormatOption::Jpeg;
        prefs.capture.delayed_capture_seconds = 5;
        prefs.recording.recording_fps = 60;
        prefs.quick_access.position = QuickAccessPosition::TopTrailing;
        prefs.history.retention_days = 45;
        prefs.annotate.default_tool = AnnotationToolType::Rectangle;
        prefs.cloud.provider = CloudProviderType::CustomHttp;
        let uploader_id = Uuid::new_v4();
        prefs.cloud.custom_uploader_id = Some(uploader_id);
        // Machine-specific fields that must NOT appear in TOML export
        prefs
            .cli_approved_callers
            .push(crate::preferences::CliApprovedCaller {
                key: "secret-caller".into(),
                display_name: "SecretCallerApp".into(),
                app_id: None,
                path: "/usr/bin/secret-caller".into(),
                decision: crate::preferences::CliCallerDecision::Allow,
                created_at: chrono::Utc::now(),
                last_used_at: chrono::Utc::now(),
            });
        prefs
            .annotate
            .ai_cli_paths
            .insert("claude".into(), "/home/user/.local/bin/claude".into());
        prefs
            .annotate
            .ai_consented_providers
            .push("cli:claude".into());

        let autos = serde_json::json!({
            "8f0c2a6e-5a1d-4b6c-9a3e-2f1b0c9d8e7a": {
                "order": 0,
                "name": "Cloud Share",
                "enabled": true,
                "capture": "area"
            }
        });

        let toml_out = ConfigurationExporter::export(&prefs, &autos);
        assert!(toml_out.contains("schema_version = 1"));
        assert!(toml_out.contains("snapshotty_min_version = \"1.0.0\""));
        assert!(!toml_out.contains("SecretCallerApp"));
        assert!(!toml_out.contains("ai_cli_paths"));
        assert!(!toml_out.contains("ai_consented_providers"));
        assert!(!toml_out.contains("/home/user/.local/bin/claude"));

        // Deterministic export check
        assert_eq!(toml_out, ConfigurationExporter::export(&prefs, &autos));

        let parsed = ConfigurationImporter::parse_and_validate(&toml_out).unwrap();
        assert!(parsed.warnings.is_empty());

        let mut target = Preferences::with_paths(&paths);
        parsed.apply_to(&mut target);
        assert_eq!(target.general.language, AppLanguage::Vi);
        assert_eq!(target.updates.channel, UpdateChannel::Beta);
        assert_eq!(target.capture.screenshot_format, ImageFormatOption::Jpeg);
        assert_eq!(target.capture.delayed_capture_seconds, 5);
        assert_eq!(target.recording.recording_fps, 60);
        assert_eq!(
            target.quick_access.position,
            QuickAccessPosition::TopTrailing
        );
        assert_eq!(target.history.retention_days, 45);
        assert_eq!(target.annotate.default_tool, AnnotationToolType::Rectangle);
        assert_eq!(target.cloud.provider, CloudProviderType::CustomHttp);
        assert_eq!(target.cloud.custom_uploader_id, Some(uploader_id));
    }

    #[test]
    fn importer_is_all_or_nothing_on_validation_errors_and_warns_non_blocking() {
        let bad_toml = r#"
schema_version = 1
[general]
appearance = "dark"
[updates]
channel = "nightly"
[shortcuts.quick_access.card_actions.copy]
key = "C"
modifiers = ["shift"]
[shortcuts.video_editor.ai_prompt]
key = "z"
modifiers = ["ctrl"]
"#;
        let errs = ConfigurationImporter::parse_and_validate(bad_toml)
            .err()
            .unwrap();
        assert!(errs.iter().any(|e| e.path == "updates.channel"));
        assert!(
            errs.iter()
                .any(|e| e.path == "shortcuts.quick_access.card_actions.copy")
        );
        assert!(
            errs.iter()
                .any(|e| e.path == "shortcuts.video_editor.ai_prompt")
        );

        // Non-blocking warning example (unknown toolbar button)
        let warn_toml = r#"
schema_version = 1
[general]
appearance = "light"
[capture.toolbar]
show_for_area = true
buttons = ["copy:C", "unknown_btn:X"]
"#;
        let ok = ConfigurationImporter::parse_and_validate(warn_toml).unwrap();
        assert_eq!(ok.warnings.len(), 1);
        let mut prefs = Preferences::default();
        ok.apply_to(&mut prefs);
        assert_eq!(prefs.general.appearance, AppearanceMode::Light);
        assert!(prefs.capture.toolbar.show_for_area);
    }

    #[test]
    fn sync_coordinator_detects_conflicts_and_auto_imports_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = PreferencesStore::new(&paths).unwrap();
        let coord = ConfigurationSyncCoordinator::new(&paths);
        let mut autos = serde_json::json!({});

        // Initial sync creates config.toml
        let r1 = coord.sync_if_safe(&store, &autos).unwrap();
        assert_eq!(r1.status, SyncStatus::Synced);
        assert!(paths.config_toml().exists());

        // Second sync without changes -> AlreadyCurrent
        let r2 = coord.sync_if_safe(&store, &autos).unwrap();
        assert_eq!(r2.status, SyncStatus::AlreadyCurrent);

        // In-app preference edit -> safe sync overwrites stale file
        store.update(|p| p.general.play_sounds = false).unwrap();
        let r3 = coord.sync_if_safe(&store, &autos).unwrap();
        assert_eq!(r3.status, SyncStatus::Synced);

        // External edit to config.toml -> background sync detects Conflict and refuses overwrite
        let external = fs::read_to_string(paths.config_toml())
            .unwrap()
            .replace("play_sounds = false", "play_sounds = true");
        fs::write(paths.config_toml(), &external).unwrap();

        store.update(|p| p.history.retention_days = 15).unwrap();
        let r4 = coord.sync_if_safe(&store, &autos).unwrap();
        assert_eq!(r4.status, SyncStatus::Conflict);
        assert!(
            fs::read_to_string(paths.config_toml())
                .unwrap()
                .contains("play_sounds = true")
        );

        // Startup auto-import applies external edit & updates signature
        let auto_res = coord.startup_auto_import(&store, &mut autos).unwrap();
        assert_eq!(auto_res.status, AutoImportStatus::Applied);
        assert!(store.get().general.play_sounds);

        // Next startup without external changes skips
        let auto_res2 = coord.startup_auto_import(&store, &mut autos).unwrap();
        assert_eq!(auto_res2.status, AutoImportStatus::SkippedUnchanged);

        // Restore defaults resets preferences & config.toml
        coord.restore_defaults(&store, &mut autos).unwrap();
        assert_eq!(store.get().history.retention_days, 30);
    }

    #[test]
    fn force_sync_after_confirmation_fails_if_file_changed_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = PreferencesStore::new(&paths).unwrap();
        let coord = ConfigurationSyncCoordinator::new(&paths);
        let autos = serde_json::json!({});

        coord.sync_if_safe(&store, &autos).unwrap();
        fs::write(
            paths.config_toml(),
            "schema_version = 1\n[general]\nplay_sounds = false\n",
        )
        .unwrap();

        let conflict = coord.sync_if_safe(&store, &autos).unwrap();
        assert_eq!(conflict.status, SyncStatus::Conflict);

        // File mutates again before user confirms
        fs::write(
            paths.config_toml(),
            "schema_version = 1\n[general]\nplay_sounds = true\n",
        )
        .unwrap();
        assert!(
            coord
                .force_sync_after_confirmation(
                    &store,
                    &autos,
                    conflict.observed_file_signature.as_deref()
                )
                .is_err()
        );
    }

    #[test]
    fn keeping_the_apps_settings_overwrites_the_external_edit_once_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = PreferencesStore::new(&paths).unwrap();
        let coord = ConfigurationSyncCoordinator::new(&paths);
        coord
            .sync_if_safe_with_automations_toml(&store, "")
            .unwrap();
        fs::write(
            paths.config_toml(),
            "schema_version = 1\n[general]\nplay_sounds = false\n",
        )
        .unwrap();
        let conflict = coord
            .sync_if_safe_with_automations_toml(&store, "")
            .unwrap();
        assert_eq!(conflict.status, SyncStatus::Conflict);

        coord
            .force_sync_with_automations_toml(
                &store,
                "",
                conflict.observed_file_signature.as_deref(),
            )
            .unwrap();
        let text = fs::read_to_string(paths.config_toml()).unwrap();
        assert!(!text.contains("play_sounds = false"));
        // The signature was recorded, so the next sync is clean.
        assert_eq!(
            coord
                .sync_if_safe_with_automations_toml(&store, "")
                .unwrap()
                .status,
            SyncStatus::AlreadyCurrent
        );
    }

    #[test]
    fn reset_restores_defaults_but_keeps_approved_callers_and_automations() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = PreferencesStore::new(&paths).unwrap();
        let coord = ConfigurationSyncCoordinator::new(&paths);
        store
            .update(|p| {
                p.history.retention_days = 7;
                p.cli_approved_callers
                    .push(crate::preferences::CliApprovedCaller {
                        key: "k".into(),
                        display_name: "Caller".into(),
                        app_id: None,
                        path: "/usr/bin/c".into(),
                        decision: crate::preferences::CliCallerDecision::Allow,
                        created_at: chrono::Utc::now(),
                        last_used_at: chrono::Utc::now(),
                    });
            })
            .unwrap();
        let section = "[automations]\n# kept\n";
        coord
            .sync_if_safe_with_automations_toml(&store, section)
            .unwrap();

        coord
            .reset_preferences_with_automations_toml(&store, section)
            .unwrap();
        assert_eq!(store.get().history.retention_days, 30);
        assert_eq!(store.get().cli_approved_callers.len(), 1);
        assert!(
            fs::read_to_string(paths.config_toml())
                .unwrap()
                .contains("# kept")
        );
        assert_eq!(
            coord
                .sync_if_safe_with_automations_toml(&store, section)
                .unwrap()
                .status,
            SyncStatus::AlreadyCurrent
        );
    }

    #[test]
    fn allow_code_steps_is_never_imported_from_toml() {
        let toml_text = r#"
schema_version = 1
[general]
allow_code_steps = true
"#;
        let validated = ConfigurationImporter::parse_and_validate(toml_text).unwrap();
        assert!(
            validated
                .warnings
                .iter()
                .any(|w| w.contains("allow_code_steps")),
            "expected warning for allow_code_steps, got {:?}",
            validated.warnings
        );
        let mut prefs = Preferences::default();
        assert!(!prefs.general.allow_code_steps);
        validated.apply_to(&mut prefs);
        assert!(
            !prefs.general.allow_code_steps,
            "allow_code_steps must stay false across TOML import"
        );
    }

    #[test]
    fn automations_section_can_be_supplied_as_finished_toml() {
        let prefs = Preferences::default();
        let section = "[automations]\n\n[automations.abc]\nname = \"From codec\"\nenabled = true\n";
        let text = ConfigurationExporter::export_with_automations_toml(&prefs, section);
        assert_eq!(text.matches("[automations]").count(), 1, "{text}");
        assert!(text.contains("[automations.abc]") && text.contains("From codec"));
        // The generic export stays as before and the rest of the file is identical.
        let generic = ConfigurationExporter::export(&prefs, &serde_json::json!({}));
        assert!(text.starts_with(generic.split("[automations]").next().unwrap().trim_end()));
        assert!(ConfigurationImporter::parse_and_validate(&text).is_ok());
    }

    #[test]
    fn sync_with_automations_toml_writes_then_refuses_to_clobber_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SnapshottyPaths::from_roots(
            dir.path().join("c"),
            dir.path().join("d"),
            dir.path().join("s"),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let store = PreferencesStore::new(&paths).unwrap();
        let coord = ConfigurationSyncCoordinator::new(&paths);
        let section = "[automations]\n\n[automations.abc]\nname = \"Mine\"\n";

        let first = coord
            .sync_if_safe_with_automations_toml(&store, section)
            .unwrap();
        assert_eq!(first.status, SyncStatus::Synced);
        let on_disk = std::fs::read_to_string(coord.config_path()).unwrap();
        assert!(on_disk.contains("name = \"Mine\""));
        let again = coord
            .sync_if_safe_with_automations_toml(&store, section)
            .unwrap();
        assert_eq!(again.status, SyncStatus::AlreadyCurrent);

        // A user edit that was not applied yet is never overwritten by the background sync.
        let edited = on_disk.replace("Mine", "Edited by hand");
        std::fs::write(coord.config_path(), &edited).unwrap();
        let blocked = coord
            .sync_if_safe_with_automations_toml(&store, section)
            .unwrap();
        assert_eq!(blocked.status, SyncStatus::Conflict);
        assert_eq!(
            std::fs::read_to_string(coord.config_path()).unwrap(),
            edited
        );
    }

    #[test]
    fn automations_nested_predicates_export_and_import() {
        let prefs = Preferences::default();
        let autos = serde_json::json!({
            "auto-cond-1": {
                "name": "Conditional Route",
                "enabled": true,
                "steps": {
                    "step1": {
                        "type": "condition",
                        "predicates": {
                            "pred1": {
                                "field": "app_name",
                                "op": "equals",
                                "value": "Firefox"
                            }
                        }
                    }
                }
            }
        });

        let toml_out = ConfigurationExporter::export(&prefs, &autos);
        assert!(
            toml_out.contains("steps.step1.predicates.pred1]"),
            "expected nested predicate section in exported TOML:\n{toml_out}"
        );
        let validated = ConfigurationImporter::parse_and_validate(&toml_out).unwrap();
        assert!(validated.automations.is_some());
    }
}
