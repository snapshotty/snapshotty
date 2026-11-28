//! Tray context-menu model. [`build_blueprint`] is a pure function of the user's preferences and live
//! recording state (so it is unit-testable); [`into_ksni_items`] converts it into `ksni` menu items.

use crate::state::{AppAction, RecordingStartMode};
use snapshotty_config::{MenuBarItemKind, MenuBarPreferences};
use snapshotty_core::L10n;
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

pub const RELEASES_URL: &str = "https://github.com/snapshotty/snapshotty/releases";

/// What a menu entry does when clicked.
#[derive(Debug, Clone)]
pub enum MenuAction {
    App(AppAction),
    OpenUrl(&'static str),
}

#[derive(Debug, Clone)]
pub enum BlueprintEntry {
    Action {
        label: String,
        icon: &'static str,
        action: Option<MenuAction>,
        enabled: bool,
    },
    Separator,
    Sub {
        label: String,
        icon: &'static str,
        items: Vec<BlueprintEntry>,
    },
}

impl BlueprintEntry {
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Action { label, .. } | Self::Sub { label, .. } => Some(label),
            Self::Separator => None,
        }
    }
}

/// Everything the menu depends on.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuInputs {
    pub recording: bool,
    pub paused: bool,
    pub elapsed_secs: u64,
    pub item_order: Vec<MenuBarItemKind>,
    pub hidden_items: BTreeSet<MenuBarItemKind>,
    pub show_item_icons: bool,
    pub automations: Vec<(Uuid, String)>,
}

/// `MM:SS` (or `H:MM:SS` from one hour), with a `|| ` prefix while paused.
pub fn format_elapsed_title(elapsed_secs: u64, paused: bool) -> String {
    let (h, m, s) = (
        elapsed_secs / 3600,
        (elapsed_secs % 3600) / 60,
        elapsed_secs % 60,
    );
    let clock = if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    };
    if paused { format!("|| {clock}") } else { clock }
}

fn tr_or(key: &str, fallback: &str) -> String {
    let value = L10n::tr(key);
    if value == key {
        fallback.to_string()
    } else {
        value
    }
}

fn action(label: String, icon: &'static str, a: AppAction) -> BlueprintEntry {
    BlueprintEntry::Action {
        label,
        icon,
        action: Some(MenuAction::App(a)),
        enabled: true,
    }
}

fn area(initial_window_mode: bool, inline_annotate: bool, delayed: bool) -> AppAction {
    AppAction::CaptureArea {
        initial_window_mode,
        inline_annotate,
        delayed,
        via_toolbar: false,
    }
}

fn kind_entry(kind: MenuBarItemKind, inp: &MenuInputs) -> BlueprintEntry {
    use MenuBarItemKind as K;
    match kind {
        K::CaptureArea => action(
            tr_or("menu.capture_area", "Capture Area"),
            "image-crop-symbolic",
            area(false, false, false),
        ),
        K::CaptureAreaAnnotate => action(
            tr_or("menu.capture_area_annotate", "Capture Area & Annotate"),
            "document-edit-symbolic",
            area(false, true, false),
        ),
        K::CaptureApplication => action(
            tr_or("menu.capture_application", "Capture Window"),
            "window-new-symbolic",
            area(true, false, false),
        ),
        K::CaptureFullscreen => action(
            tr_or("menu.capture_fullscreen", "Capture Fullscreen"),
            "video-display-symbolic",
            AppAction::CaptureFullscreen { delayed: false },
        ),
        K::CaptureActiveWindow => action(
            tr_or("menu.capture_active_window", "Capture Active Window"),
            "focus-windows-symbolic",
            AppAction::CaptureActiveWindow,
        ),
        K::ScrollingCapture => action(
            tr_or("menu.scrolling_capture", "Scrolling Capture"),
            "go-down-symbolic",
            AppAction::CaptureScrolling,
        ),
        K::CaptureOcr => action(
            tr_or("menu.capture_ocr", "Capture Text (OCR)"),
            "insert-text-symbolic",
            AppAction::CaptureOcr { translate: false },
        ),
        K::CaptureTranslate => action(
            tr_or("menu.capture_translate", "Snip to Translate"),
            "preferences-desktop-locale-symbolic",
            AppAction::CaptureOcr { translate: true },
        ),
        K::CaptureSmartElement => action(
            tr_or("menu.capture_smart_element", "Capture Smart Element"),
            "view-grid-symbolic",
            AppAction::CaptureSmartElement,
        ),
        K::CaptureObjectCutout => action(
            tr_or("menu.capture_object_cutout", "Object Cutout"),
            "edit-cut-symbolic",
            AppAction::CaptureObjectCutout,
        ),
        K::CaptureDelayed => action(
            tr_or("menu.capture_delayed", "Delayed Area Capture"),
            "alarm-symbolic",
            area(false, false, true),
        ),
        K::CaptureDelayedFullscreen => action(
            tr_or(
                "menu.capture_delayed_fullscreen",
                "Delayed Fullscreen Capture",
            ),
            "alarm-symbolic",
            AppAction::CaptureFullscreen { delayed: true },
        ),
        K::Automations => {
            let mut items: Vec<BlueprintEntry> = if inp.automations.is_empty() {
                vec![BlueprintEntry::Action {
                    label: tr_or("menu.no_automations", "No Automations"),
                    icon: "",
                    action: None,
                    enabled: false,
                }]
            } else {
                inp.automations
                    .iter()
                    .map(|(id, name)| {
                        action(
                            name.clone(),
                            "media-playback-start-symbolic",
                            AppAction::RunAutomation {
                                ref_str: id.hyphenated().to_string(),
                                files: Vec::new(),
                                external: false,
                            },
                        )
                    })
                    .collect()
            };
            items.push(BlueprintEntry::Separator);
            items.push(action(
                tr_or("menu.manage_automations", "Manage Automations…"),
                "preferences-other-symbolic",
                AppAction::OpenPreferences {
                    tab: Some("automations".to_string()),
                },
            ));
            BlueprintEntry::Sub {
                label: tr_or("menu.automations", "Automations"),
                icon: "emblem-system-symbolic",
                items,
            }
        }
        K::RecordArea => action(
            tr_or("menu.record_area", "Record Area"),
            "media-record-symbolic",
            AppAction::StartRecording {
                mode: RecordingStartMode::Area,
            },
        ),
        K::RecordScreen => action(
            tr_or("menu.record_screen", "Record Screen"),
            "video-display-symbolic",
            AppAction::StartRecording {
                mode: RecordingStartMode::Screen,
            },
        ),
        K::RecordApplication => action(
            tr_or("menu.record_application", "Record Window"),
            "window-new-symbolic",
            AppAction::StartRecording {
                mode: RecordingStartMode::Window,
            },
        ),
        K::OpenAnnotate => action(
            tr_or("menu.open_annotate", "Open Annotate"),
            "document-edit-symbolic",
            AppAction::OpenAnnotate {
                path: None,
                quick_access_id: None,
            },
        ),
        K::CombineImages => action(
            tr_or("menu.combine_images", "Combine Images"),
            "view-dual-symbolic",
            AppAction::OpenCombine { files: Vec::new() },
        ),
        K::PickColor => action(
            tr_or("menu.pick_color", "Pick Color"),
            "color-select-symbolic",
            AppAction::PickColor,
        ),
        K::MeasureScreen => action(
            tr_or("menu.measure_screen", "Measure Screen"),
            "applications-engineering-symbolic",
            AppAction::MeasureScreen,
        ),
        K::EditVideo => action(
            tr_or("menu.edit_video", "Video Editor"),
            "video-x-generic-symbolic",
            AppAction::OpenVideoEditor {
                path: None,
                quick_access_id: None,
            },
        ),
        K::CloudUploads => action(
            tr_or("menu.cloud_uploads", "Cloud Uploads"),
            "weather-overcast-symbolic",
            AppAction::OpenCloudUploads,
        ),
        K::OpenHistory => action(
            tr_or("menu.open_history", "Capture History"),
            "document-open-recent-symbolic",
            AppAction::ToggleHistory,
        ),
        K::ShortcutList => action(
            tr_or("menu.shortcut_list", "Keyboard Shortcuts"),
            "input-keyboard-symbolic",
            AppAction::ToggleShortcutOverlay,
        ),
        K::CheckForUpdates => BlueprintEntry::Action {
            label: tr_or("menu.check_updates", "Check for Updates…"),
            icon: "software-update-available-symbolic",
            action: Some(MenuAction::OpenUrl(RELEASES_URL)),
            enabled: true,
        },
    }
}

/// Builds the full menu: recording controls, the user's ordered/visible items, then the fixed footer.
pub fn build_blueprint(inp: &MenuInputs) -> Vec<BlueprintEntry> {
    let mut out = Vec::new();

    if inp.recording {
        let clock = format_elapsed_title(inp.elapsed_secs, false);
        out.push(action(
            format!(
                "{}  {clock}",
                tr_or("menu.stop_recording", "Stop Recording")
            ),
            "media-playback-stop-symbolic",
            AppAction::StopRecording,
        ));
        out.push(if inp.paused {
            action(
                tr_or("menu.resume_recording", "Resume Recording"),
                "media-playback-start-symbolic",
                AppAction::PauseResumeRecording,
            )
        } else {
            action(
                tr_or("menu.pause_recording", "Pause Recording"),
                "media-playback-pause-symbolic",
                AppAction::PauseResumeRecording,
            )
        });
        out.push(action(
            tr_or("menu.restart_recording", "Restart Recording"),
            "view-refresh-symbolic",
            AppAction::RestartRecording,
        ));
        out.push(action(
            tr_or("menu.cancel_recording", "Cancel & Delete Recording"),
            "user-trash-symbolic",
            AppAction::CancelDeleteRecording,
        ));
        out.push(BlueprintEntry::Separator);
    }

    let mut user_items = 0usize;
    for kind in MenuBarPreferences::normalized_order(&inp.item_order) {
        if inp.hidden_items.contains(&kind) {
            continue;
        }
        out.push(kind_entry(kind, inp));
        user_items += 1;
    }
    if user_items > 0 {
        out.push(BlueprintEntry::Separator);
    }

    out.push(action(
        tr_or("menu.whats_new", "What's New"),
        "starred-symbolic",
        AppAction::OpenWhatsNew,
    ));
    out.push(action(
        tr_or("menu.preferences", "Preferences…"),
        "preferences-system-symbolic",
        AppAction::OpenPreferences { tab: None },
    ));
    out.push(BlueprintEntry::Separator);
    out.push(action(
        tr_or("menu.quit", "Quit Snapshotty"),
        "application-exit-symbolic",
        AppAction::Quit,
    ));
    strip_icons_if_hidden(&mut out, inp.show_item_icons);
    out
}

fn strip_icons_if_hidden(entries: &mut [BlueprintEntry], show: bool) {
    if show {
        return;
    }
    for e in entries {
        match e {
            BlueprintEntry::Action { icon, .. } => *icon = "",
            BlueprintEntry::Sub { icon, items, .. } => {
                *icon = "";
                strip_icons_if_hidden(items, false);
            }
            BlueprintEntry::Separator => {}
        }
    }
}

/// Converts a blueprint into `ksni` menu items; `dispatch` runs when an entry is activated.
pub fn into_ksni_items<T: 'static>(
    entries: Vec<BlueprintEntry>,
    dispatch: Arc<dyn Fn(&MenuAction) + Send + Sync>,
) -> Vec<ksni::MenuItem<T>> {
    use ksni::menu::{StandardItem, SubMenu};
    entries
        .into_iter()
        .map(|entry| match entry {
            BlueprintEntry::Separator => ksni::MenuItem::Separator,
            BlueprintEntry::Action {
                label,
                icon,
                action,
                enabled,
            } => {
                let dispatch = Arc::clone(&dispatch);
                StandardItem {
                    label,
                    icon_name: icon.to_string(),
                    enabled,
                    activate: Box::new(move |_tray: &mut T| {
                        if let Some(a) = &action {
                            dispatch(a);
                        }
                    }),
                    ..Default::default()
                }
                .into()
            }
            BlueprintEntry::Sub { label, icon, items } => SubMenu {
                label,
                icon_name: icon.to_string(),
                submenu: into_ksni_items(items, Arc::clone(&dispatch)),
                ..Default::default()
            }
            .into(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> MenuInputs {
        MenuInputs {
            recording: false,
            paused: false,
            elapsed_secs: 0,
            item_order: MenuBarItemKind::default_order(),
            hidden_items: BTreeSet::new(),
            show_item_icons: false,
            automations: Vec::new(),
        }
    }

    fn labels(entries: &[BlueprintEntry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|e| e.label().map(str::to_string))
            .collect()
    }

    #[test]
    fn elapsed_title_formats_clock_and_pause_prefix() {
        assert_eq!(format_elapsed_title(0, false), "00:00");
        assert_eq!(format_elapsed_title(75, false), "01:15");
        assert_eq!(format_elapsed_title(75, true), "|| 01:15");
        assert_eq!(format_elapsed_title(3661, false), "1:01:01");
    }

    #[test]
    fn hidden_items_are_skipped_and_order_is_honored() {
        let mut inp = inputs();
        inp.item_order = vec![MenuBarItemKind::PickColor, MenuBarItemKind::CaptureArea];
        inp.hidden_items.insert(MenuBarItemKind::CaptureFullscreen);
        let l = labels(&build_blueprint(&inp));
        let pick = l.iter().position(|s| s == "Pick Color").unwrap();
        let area = l.iter().position(|s| s == "Capture Area").unwrap();
        assert!(pick < area);
        assert!(!l.iter().any(|s| s == "Capture Fullscreen"));
        assert_eq!(l.last().unwrap(), "Quit Snapshotty");
    }

    #[test]
    fn recording_header_and_pause_label() {
        let mut inp = inputs();
        inp.recording = true;
        inp.elapsed_secs = 65;
        let l = labels(&build_blueprint(&inp));
        assert_eq!(l[0], "Stop Recording  01:05");
        assert_eq!(l[1], "Pause Recording");
        inp.paused = true;
        let l = labels(&build_blueprint(&inp));
        assert_eq!(l[1], "Resume Recording");
        assert!(
            !labels(&build_blueprint(&inputs()))
                .iter()
                .any(|s| s.starts_with("Stop Recording"))
        );
    }

    #[test]
    fn automations_submenu_lists_entries_or_placeholder() {
        let find_sub = |entries: &[BlueprintEntry]| -> Vec<BlueprintEntry> {
            entries
                .iter()
                .find_map(|e| match e {
                    BlueprintEntry::Sub { label, items, .. } if label == "Automations" => {
                        Some(items.clone())
                    }
                    _ => None,
                })
                .expect("automations submenu")
        };
        let empty = find_sub(&build_blueprint(&inputs()));
        assert_eq!(empty[0].label(), Some("No Automations"));
        assert!(matches!(
            empty[0],
            BlueprintEntry::Action { enabled: false, .. }
        ));

        let mut inp = inputs();
        let id = Uuid::new_v4();
        inp.automations.push((id, "Cloud Share".into()));
        let items = find_sub(&build_blueprint(&inp));
        assert_eq!(items[0].label(), Some("Cloud Share"));
        match &items[0] {
            BlueprintEntry::Action {
                action:
                    Some(MenuAction::App(AppAction::RunAutomation {
                        ref_str, external, ..
                    })),
                ..
            } => {
                assert_eq!(ref_str, &id.hyphenated().to_string());
                assert!(!external);
            }
            other => panic!("unexpected entry {other:?}"),
        }
    }

    #[test]
    fn icons_only_present_when_enabled() {
        let mut inp = inputs();
        let none = build_blueprint(&inp);
        assert!(none.iter().all(|e| match e {
            BlueprintEntry::Action { icon, .. } | BlueprintEntry::Sub { icon, .. } =>
                icon.is_empty(),
            BlueprintEntry::Separator => true,
        }));
        inp.show_item_icons = true;
        let some = build_blueprint(&inp);
        assert!(
            some.iter()
                .any(|e| matches!(e, BlueprintEntry::Action { icon, .. } if !icon.is_empty()))
        );
    }

    #[test]
    fn record_area_is_present_before_record_screen_even_for_legacy_order() {
        let mut inp = inputs();
        inp.item_order.retain(|k| *k != MenuBarItemKind::RecordArea);
        let l = labels(&build_blueprint(&inp));
        let ra = l
            .iter()
            .position(|s| s == "Record Area")
            .expect("Record Area missing");
        let rs = l
            .iter()
            .position(|s| s == "Record Screen")
            .expect("Record Screen missing");
        let rw = l
            .iter()
            .position(|s| s == "Record Window")
            .expect("Record Window missing");
        assert_eq!(
            ra + 1,
            rs,
            "Record Area should appear immediately before Record Screen"
        );
        assert!(rs < rw);
    }
}
