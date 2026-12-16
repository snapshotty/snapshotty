//! Core Settings Tabs: General, Menu Bar, Capture, Recording, Annotate, Quick Access, History.

use super::sys_integration::{autostart_enabled, set_autostart, set_url_scheme_handler};
use super::ui_kit::{
    TabEnv, apply_theme, apply_theme_with, choose_file_open, choose_file_save, confirm, message,
    opts, pill_button,
};
use crate::state::AppAction;
use gtk4::prelude::*;
use snapshotty_config::{
    AnnotateClipboardImageBehavior, AppearanceMode, ClipboardImageContentOption, ImageFormatOption,
    MagnifierSizeOption, MenuBarIconStyle, MenuBarItemKind, QuickAccessAnimationStyle,
    QuickAccessPosition, RecordingOutputMode, VideoFormat, VideoQuality,
};
use snapshotty_core::AppLanguage;

pub fn general(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("general");
    let page = k.page(
        "General",
        "Language, appearance, startup behavior and default save path.",
    );

    let app_card = k.card(&page, Some("Appearance & Behavior"));
    k.dropdown_row(
        &app_card,
        "Language",
        Some("Localization used across menus and dialogs"),
        AppLanguage::ALL
            .into_iter()
            .map(|l| (l, l.native_name().to_string()))
            .collect(),
        |p| p.general.language,
        |p, v| p.general.language = v,
    );
    let k_theme = k.clone();
    k.dropdown_row(
        &app_card,
        "Appearance",
        Some("System matches the desktop light/dark preference"),
        opts(&[
            (AppearanceMode::System, "System"),
            (AppearanceMode::Light, "Light"),
            (AppearanceMode::Dark, "Dark"),
        ]),
        |p| p.general.appearance,
        move |p, v| {
            p.general.appearance = v;
            apply_theme(&k_theme.ctx);
        },
    );
    let k_glass = k.clone();
    k.switch_row(
        &app_card,
        "Liquid Glass surfaces",
        Some("Translucent panels and HUDs; off makes them solid"),
        |p| p.general.use_liquid_glass,
        move |p, v| {
            p.general.use_liquid_glass = v;
            apply_theme_with(&k_glass.ctx, v);
        },
    );
    k.switch_row(
        &app_card,
        "Play capture & feedback sounds",
        None,
        |p| p.general.play_sounds,
        |p, v| p.general.play_sounds = v,
    );

    let sys_card = k.card(&page, Some("System & Files"));
    k.switch_row_then(
        &sys_card,
        "Start Snapshotty at login",
        Some("Install XDG autostart desktop entry"),
        |p| p.general.start_at_login || autostart_enabled(),
        |p, v| p.general.start_at_login = v,
        |on| {
            let _ = set_autostart(on);
        },
    );
    k.switch_row(
        &sys_card,
        "Show tray / menu bar icon",
        None,
        |p| p.general.show_menu_bar_icon,
        |p, v| p.general.show_menu_bar_icon = v,
    );
    k.switch_row_then(
        &sys_card,
        "Enable snapshotty:// URL scheme",
        Some("Allow deep links for captures, settings, and automations"),
        |p| p.general.url_scheme_enabled,
        |p, v| p.general.url_scheme_enabled = v,
        |on| {
            let _ = set_url_scheme_handler(on);
        },
    );
    let k_exp = k.clone();
    k.folder_row(
        &sys_card,
        "Default Export Folder",
        Some("Where Save sends screenshots and recordings"),
        move |p| {
            if p.general.export_location.trim().is_empty() {
                k_exp
                    .ctx
                    .paths
                    .default_export_dir()
                    .to_string_lossy()
                    .into_owned()
            } else {
                p.general.export_location.clone()
            }
        },
        |p, path| p.general.export_location = path,
    );

    updates_card(&k, &page);
    settings_file_card(env, &k, &page);

    page
}

/// "Check for updates" (off by default: it contacts GitHub) with a manual "Check now".
fn updates_card(k: &super::ui_kit::Kit, page: &gtk4::Box) {
    let card = k.card(page, Some("Updates"));
    k.switch_row(
        &card,
        "Check for updates once a day",
        Some("Asks GitHub for the newest release. Nothing else is sent. Off by default."),
        |p| p.updates.check_for_updates,
        |p, v| p.updates.check_for_updates = v,
    );
    k.dropdown_row(
        &card,
        "Release channel",
        Some("Beta also announces pre-releases"),
        opts(&[
            (snapshotty_config::UpdateChannel::Stable, "Stable"),
            (snapshotty_config::UpdateChannel::Beta, "Beta"),
        ]),
        |p| p.updates.channel,
        |p, v| p.updates.channel = v,
    );
    let k_now = k.clone();
    k.button_row(
        &card,
        "Check now",
        Some(concat!("You have version ", env!("CARGO_PKG_VERSION"))),
        "Check",
        move |btn| {
            btn.set_sensitive(false);
            let channel = k_now.ctx.prefs().updates.channel;
            let k = k_now.clone();
            let btn = btn.clone();
            crate::overlays::common::run_blocking(
                move || crate::updates::fetch_update(env!("CARGO_PKG_VERSION"), channel),
                move |res| {
                    btn.set_sensitive(true);
                    match res {
                        Ok(Some(u)) => {
                            let url = u.url.clone();
                            confirm(
                                k.parent_window().as_ref(),
                                &format!("Snapshotty {} is available", u.version),
                                &format!("You have {}.", env!("CARGO_PKG_VERSION")),
                                "View Release",
                                move || crate::state::AppContext::open_url(&url),
                            );
                        }
                        Ok(None) => k.toast_ok("Snapshotty is up to date"),
                        Err(e) => k.toast_err(&format!("Could not check for updates: {e}")),
                    }
                },
            );
        },
    );
}

/// Import, export and reset of the settings file, plus the banner shown when `config.toml` was
/// edited outside Snapshotty and Snapshotty refused to overwrite it.
fn settings_file_card(env: &TabEnv, k: &super::ui_kit::Kit, page: &gtk4::Box) {
    let card = k.card(page, Some("Settings File"));

    if let Some(signature) = k.ctx.config_conflict() {
        let holder = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let use_file = pill_button("Use the File");
        let keep_app = pill_button("Keep App Settings");
        holder.append(&use_file);
        holder.append(&keep_app);
        k.row(
            &card,
            "config.toml was changed outside Snapshotty",
            Some("Snapshotty has not overwritten it. Choose which version to keep."),
            &holder,
        );
        {
            let k = k.clone();
            let reload = env.reload.clone();
            use_file.connect_clicked(move |_| {
                let path = k.ctx.paths.config_toml();
                match std::fs::read_to_string(&path) {
                    Ok(text) => match k.ctx.import_config_text(&text) {
                        Ok(notes) => {
                            k.toast_ok("Settings loaded from config.toml");
                            if !notes.is_empty() {
                                message(
                                    k.parent_window().as_ref(),
                                    "Loaded with notes",
                                    &notes.join("\n"),
                                );
                            }
                            reload();
                        }
                        Err(errors) => message(
                            k.parent_window().as_ref(),
                            "config.toml was not applied",
                            &errors.join("\n"),
                        ),
                    },
                    Err(e) => k.toast_err(&format!("Could not read config.toml: {e}")),
                }
            });
        }
        {
            let k = k.clone();
            let reload = env.reload.clone();
            keep_app.connect_clicked(move |_| {
                let k2 = k.clone();
                let reload = reload.clone();
                let signature = signature.clone();
                confirm(
                    k.parent_window().as_ref(),
                    "Overwrite config.toml?",
                    "The changes made to the file outside Snapshotty are discarded.",
                    "Overwrite",
                    move || match k2.ctx.keep_app_config(&signature) {
                        Ok(()) => {
                            k2.toast_ok("config.toml now matches your settings");
                            reload();
                        }
                        Err(e) => k2.toast_err(&e),
                    },
                );
            });
        }
    }

    let k_exp = k.clone();
    k.button_row(
        &card,
        "Export Settings…",
        Some("Save your settings and automations as a config.toml file"),
        "Export",
        move |_| {
            let k = k_exp.clone();
            choose_file_save(
                k.parent_window().as_ref(),
                "Export Settings",
                "config.toml",
                &[("TOML", &["*.toml"])],
                move |path| {
                    let Some(text) = k.ctx.export_config_text() else {
                        k.toast_err("Settings are busy; try again");
                        return;
                    };
                    match std::fs::write(&path, text) {
                        Ok(()) => k.toast_ok("Settings exported"),
                        Err(e) => k.toast_err(&format!("Could not write the file: {e}")),
                    }
                },
            );
        },
    );

    let k_imp = k.clone();
    let reload_imp = env.reload.clone();
    k.button_row(
        &card,
        "Import Settings…",
        Some("Replace your settings, and automations if the file has them"),
        "Import",
        move |_| {
            let k = k_imp.clone();
            let reload = reload_imp.clone();
            choose_file_open(
                k.parent_window().as_ref(),
                "Import Settings",
                &[("TOML", &["*.toml"])],
                move |path| {
                    let text = match std::fs::read_to_string(&path) {
                        Ok(t) => t,
                        Err(e) => {
                            k.toast_err(&format!("Could not read the file: {e}"));
                            return;
                        }
                    };
                    let k2 = k.clone();
                    confirm(
                        k.parent_window().as_ref(),
                        "Import these settings?",
                        "Your current settings are replaced. Automations in the file replace yours.",
                        "Import",
                        move || match k2.ctx.import_config_text(&text) {
                            Ok(notes) => {
                                k2.toast_ok("Settings imported");
                                if !notes.is_empty() {
                                    message(
                                        k2.parent_window().as_ref(),
                                        "Imported with notes",
                                        &notes.join("\n"),
                                    );
                                }
                                reload();
                            }
                            Err(errors) => message(
                                k2.parent_window().as_ref(),
                                "Nothing was imported",
                                &errors.join("\n"),
                            ),
                        },
                    );
                },
            );
        },
    );

    let k_rst = k.clone();
    let reload_rst = env.reload.clone();
    k.button_row(
        &card,
        "Reset All Settings",
        Some("Return every setting to its default. Automations, history and files are kept"),
        "Reset…",
        move |_| {
            let k = k_rst.clone();
            let reload = reload_rst.clone();
            confirm(
                k_rst.parent_window().as_ref(),
                "Reset all settings?",
                "Every setting returns to its default. Automations, history and saved files are not touched.",
                "Reset",
                move || match k.ctx.reset_settings() {
                    Ok(()) => {
                        k.toast_ok("Settings reset to defaults");
                        reload();
                    }
                    Err(e) => k.toast_err(&e),
                },
            );
        },
    );
}

pub fn menu_bar(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("menu-bar");
    let page = k.page(
        "Menu Bar",
        "Customize the system tray indicator icon and menu layout.",
    );
    let card = k.card(&page, Some("Tray Appearance"));
    k.dropdown_row(
        &card,
        "Icon Style",
        None,
        opts(&[
            (MenuBarIconStyle::Default, "Snapshotty Default"),
            (MenuBarIconStyle::CameraViewfinder, "Viewfinder"),
            (MenuBarIconStyle::CameraFill, "Camera Fill"),
            (MenuBarIconStyle::Scissors, "Scissors"),
            (MenuBarIconStyle::PhotoOnRectangle, "Frames"),
        ]),
        |p| p.menu_bar.icon_style,
        |p, v| p.menu_bar.icon_style = v,
    );
    k.switch_row(
        &card,
        "Show item icons in menu",
        None,
        |p| p.menu_bar.show_item_icons,
        |p, v| p.menu_bar.show_item_icons = v,
    );

    let items_card = k.card(&page, Some("Menu Items"));
    let menu_labels: &[(MenuBarItemKind, &str)] = &[
        (MenuBarItemKind::CaptureArea, "Capture Area"),
        (
            MenuBarItemKind::CaptureAreaAnnotate,
            "Capture Area & Annotate",
        ),
        (MenuBarItemKind::CaptureApplication, "Capture Window"),
        (MenuBarItemKind::CaptureFullscreen, "Capture Fullscreen"),
        (
            MenuBarItemKind::CaptureActiveWindow,
            "Capture Active Window",
        ),
        (MenuBarItemKind::ScrollingCapture, "Scrolling Capture"),
        (MenuBarItemKind::CaptureOcr, "Capture Text (OCR)"),
        (MenuBarItemKind::CaptureTranslate, "Snip to Translate"),
        (
            MenuBarItemKind::CaptureSmartElement,
            "Capture Smart Element",
        ),
        (MenuBarItemKind::CaptureObjectCutout, "Object Cutout"),
        (MenuBarItemKind::CaptureDelayed, "Delayed Area Capture"),
        (
            MenuBarItemKind::CaptureDelayedFullscreen,
            "Delayed Fullscreen Capture",
        ),
        (MenuBarItemKind::Automations, "Automations"),
        (MenuBarItemKind::RecordArea, "Record Area"),
        (MenuBarItemKind::RecordScreen, "Record Screen"),
        (MenuBarItemKind::RecordApplication, "Record Window"),
        (MenuBarItemKind::OpenAnnotate, "Open Annotate"),
        (MenuBarItemKind::CombineImages, "Combine Images"),
        (MenuBarItemKind::PickColor, "Pick Color"),
        (MenuBarItemKind::MeasureScreen, "Measure Screen"),
        (MenuBarItemKind::EditVideo, "Video Editor"),
        (MenuBarItemKind::CloudUploads, "Cloud Uploads"),
        (MenuBarItemKind::OpenHistory, "Capture History"),
        (MenuBarItemKind::ShortcutList, "Keyboard Shortcuts"),
    ];
    for &(kind, label) in menu_labels {
        k.switch_row(
            &items_card,
            label,
            None,
            move |p| !p.menu_bar.hidden_items.contains(&kind),
            move |p, visible| {
                if visible {
                    p.menu_bar.hidden_items.remove(&kind);
                } else {
                    p.menu_bar.hidden_items.insert(kind);
                }
            },
        );
    }
    page
}

pub fn capture(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("capture");
    let page = k.page(
        "Capture",
        "Screenshot templates, file formats, magnifier, and overlay HUD.",
    );

    let out_card = k.card(&page, Some("Image Output & Naming"));
    k.dropdown_row(
        &out_card,
        "Screenshot Format",
        None,
        opts(&[
            (ImageFormatOption::Png, "PNG (Lossless)"),
            (ImageFormatOption::Jpeg, "JPEG"),
            (ImageFormatOption::Webp, "WebP"),
            (ImageFormatOption::Avif, "AVIF"),
            (ImageFormatOption::Heic, "HEIC"),
        ]),
        |p| p.capture.screenshot_format,
        |p, v| p.capture.screenshot_format = v,
    );
    k.dropdown_row(
        &out_card,
        "Clipboard Copy Mode",
        None,
        opts(&[
            (
                ClipboardImageContentOption::ImageAndFile,
                "Image + File URI",
            ),
            (ClipboardImageContentOption::ImageOnly, "Image Pixels Only"),
        ]),
        |p| p.capture.clipboard_content,
        |p, v| p.capture.clipboard_content = v,
    );
    k.entry_row(
        &out_card,
        "Screenshot Name Template",
        Some("Tokens: {type}, {date}, {time}, {app}, {title}"),
        "Screenshot {date} at {time}",
        |p| p.capture.screenshot_template.clone(),
        |p, v| p.capture.screenshot_template = v,
    );

    let area_card = k.card(&page, Some("Selection & Magnifier"));
    k.switch_row(
        &area_card,
        "Freeze desktop while selecting area",
        None,
        |p| p.capture.freeze_area,
        |p, v| p.capture.freeze_area = v,
    );
    k.switch_row(
        &area_card,
        "Crop background cutouts to the subject",
        Some("After removing the background, trim the empty border around what is left"),
        |p| p.capture.background_cutout_auto_crop,
        |p, v| p.capture.background_cutout_auto_crop = v,
    );
    k.dropdown_row(
        &area_card,
        "Screen ruler unit",
        Some("Tab switches it while measuring"),
        opts(&[
            (snapshotty_config::MeasureUnit::Points, "Points (logical)"),
            (snapshotty_config::MeasureUnit::Pixels, "Pixels (physical)"),
        ]),
        |p| p.capture.screen_ruler_unit,
        |p, v| p.capture.screen_ruler_unit = v,
    );
    k.switch_row(
        &area_card,
        "Show hints in Scrolling Capture",
        Some("A short how-to at the top of the scrolling capture panel"),
        |p| p.capture.scrolling_show_hints,
        |p, v| p.capture.scrolling_show_hints = v,
    );
    k.switch_row(
        &area_card,
        "Show dimensions & helper HUD",
        None,
        |p| p.capture.show_selection_area_overlay,
        |p, v| p.capture.show_selection_area_overlay = v,
    );
    k.switch_row(
        &area_card,
        "Show magnifier loupe by default",
        None,
        |p| p.capture.show_magnifier_by_default,
        |p, v| p.capture.show_magnifier_by_default = v,
    );
    k.dropdown_row(
        &area_card,
        "Magnifier Size",
        None,
        opts(&[
            (MagnifierSizeOption::Small, "Small"),
            (MagnifierSizeOption::Medium, "Medium"),
            (MagnifierSizeOption::Large, "Large"),
        ]),
        |p| p.capture.magnifier_size,
        |p, v| p.capture.magnifier_size = v,
    );
    k.switch_row(
        &area_card,
        "Hide desktop icons during capture",
        None,
        |p| p.capture.hide_desktop_icons,
        |p, v| p.capture.hide_desktop_icons = v,
    );
    k.switch_row(
        &area_card,
        "Include mouse cursor in screenshots",
        None,
        |p| p.capture.screenshot_show_cursor,
        |p, v| p.capture.screenshot_show_cursor = v,
    );
    k.switch_row(
        &area_card,
        "Include window drop shadows",
        None,
        |p| p.capture.include_window_shadow,
        |p, v| p.capture.include_window_shadow = v,
    );
    k.spin_row(
        &area_card,
        "Delayed Capture Countdown (s)",
        None,
        1.0,
        30.0,
        1.0,
        0,
        |p| f64::from(p.capture.delayed_capture_seconds),
        |p, v| p.capture.delayed_capture_seconds = v.round() as u32,
    );

    let after_card = k.card(&page, Some("After Screenshot Actions"));
    k.switch_row(
        &after_card,
        "Show Quick Access card",
        None,
        |p| p.capture.after_capture.screenshot.quick_access,
        |p, v| p.capture.after_capture.screenshot.quick_access = v,
    );
    k.switch_row(
        &after_card,
        "Save to export directory automatically",
        None,
        |p| p.capture.after_capture.screenshot.save,
        |p, v| p.capture.after_capture.screenshot.save = v,
    );
    k.switch_row(
        &after_card,
        "Copy to clipboard automatically",
        None,
        |p| p.capture.after_capture.screenshot.copy_file,
        |p, v| p.capture.after_capture.screenshot.copy_file = v,
    );
    k.switch_row(
        &after_card,
        "Open Annotation Studio immediately",
        None,
        |p| p.capture.after_capture.screenshot.open_annotate,
        |p, v| p.capture.after_capture.screenshot.open_annotate = v,
    );

    page
}

pub fn recording(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("recording");
    let page = k.page(
        "Recording",
        "Video/GIF encoding, audio capture, Studio cursor tracking, and HUD.",
    );

    let enc_card = k.card(&page, Some("Video & Audio Encoding"));
    k.dropdown_row(
        &enc_card,
        "Default Container",
        None,
        opts(&[(VideoFormat::Mp4, "MP4 (H.264)"), (VideoFormat::Mov, "MOV")]),
        |p| p.recording.recording_format,
        |p, v| p.recording.recording_format = v,
    );
    k.dropdown_row(
        &enc_card,
        "Video Quality",
        None,
        opts(&[
            (VideoQuality::High, "High"),
            (VideoQuality::Medium, "Medium"),
            (VideoQuality::Low, "Low"),
        ]),
        |p| p.recording.recording_quality,
        |p, v| p.recording.recording_quality = v,
    );
    let cam_card = k.card(&page, Some("Camera in Recordings"));
    let cameras = crate::backend::camera::list_cameras();
    if cameras.is_empty() {
        k.row(
            &cam_card,
            "Camera",
            Some("No camera was found. The Camera button in the recording bar is disabled until one is connected"),
            &gtk4::Label::new(Some("None")),
        );
    } else {
        let mut choices: Vec<(usize, String)> = vec![(0, "First available".to_string())];
        choices.extend(
            cameras
                .iter()
                .enumerate()
                .map(|(i, c)| (i + 1, c.name.clone())),
        );
        let paths: Vec<String> = cameras.iter().map(|c| c.path.clone()).collect();
        let paths_get = paths.clone();
        k.dropdown_row(
            &cam_card,
            "Camera",
            Some("Recorded with the screen and added as a picture-in-picture when you stop"),
            choices,
            move |p| {
                paths_get
                    .iter()
                    .position(|d| *d == p.recording.camera_device_id)
                    .map_or(0, |i| i + 1)
            },
            move |p, i| {
                p.recording.camera_device_id = i
                    .checked_sub(1)
                    .and_then(|i| paths.get(i))
                    .cloned()
                    .unwrap_or_default();
            },
        );
    }
    k.dropdown_row(
        &cam_card,
        "Shape",
        None,
        opts(&[(0usize, "Circle"), (1, "Square"), (2, "Rectangle")]),
        |p| match p.recording.camera_shape.as_str() {
            "square" => 1,
            "rectangle" => 2,
            _ => 0,
        },
        |p, i| {
            p.recording.camera_shape = ["circle", "square", "rectangle"][i.min(2)].to_string();
        },
    );
    k.switch_row(
        &cam_card,
        "Mirror the picture",
        Some("Like a mirror, as most video calls show you"),
        |p| p.recording.camera_mirror,
        |p, v| p.recording.camera_mirror = v,
    );
    k.spin_row(
        &cam_card,
        "Size (% of the video width)",
        None,
        10.0,
        50.0,
        1.0,
        0,
        |p| (p.recording.camera_size * 100.0).round(),
        |p, v| p.recording.camera_size = v / 100.0,
    );
    k.spin_row(
        &cam_card,
        "Corner radius (square and rectangle)",
        None,
        0.0,
        80.0,
        2.0,
        0,
        |p| p.recording.camera_corner_radius,
        |p, v| p.recording.camera_corner_radius = v,
    );

    let keys_card = k.card(&page, Some("Keystrokes in Recordings"));
    k.switch_row(
        &keys_card,
        "Show keystrokes",
        Some("Shows shortcuts like Ctrl + Shift + K in the video. Reads your keyboard only while recording; needs the \"input\" user group"),
        |p| p.recording.recording_show_keystrokes,
        |p, v| p.recording.recording_show_keystrokes = v,
    );
    k.switch_row(
        &keys_card,
        "Show every key, including typed text",
        Some("Off keeps typed text and passwords out of the video. Turn on only for tutorials without secrets"),
        |p| p.recording.keystroke_overlay.show_all_keys,
        |p, v| p.recording.keystroke_overlay.show_all_keys = v,
    );
    k.dropdown_row(
        &keys_card,
        "Position",
        None,
        opts(&[
            (
                snapshotty_config::KeystrokeOverlayPosition::BottomCenter,
                "Bottom center",
            ),
            (
                snapshotty_config::KeystrokeOverlayPosition::BottomLeft,
                "Bottom left",
            ),
            (
                snapshotty_config::KeystrokeOverlayPosition::BottomRight,
                "Bottom right",
            ),
            (
                snapshotty_config::KeystrokeOverlayPosition::TopCenter,
                "Top center",
            ),
            (
                snapshotty_config::KeystrokeOverlayPosition::TopLeft,
                "Top left",
            ),
            (
                snapshotty_config::KeystrokeOverlayPosition::TopRight,
                "Top right",
            ),
        ]),
        |p| p.recording.keystroke_overlay.position,
        |p, v| p.recording.keystroke_overlay.position = v,
    );
    k.spin_row(
        &keys_card,
        "Text size",
        None,
        10.0,
        48.0,
        2.0,
        0,
        |p| p.recording.keystroke_overlay.font_size,
        |p, v| p.recording.keystroke_overlay.font_size = v,
    );
    k.spin_row(
        &keys_card,
        "Seconds on screen",
        None,
        0.3,
        10.0,
        0.1,
        1,
        |p| p.recording.keystroke_overlay.display_duration,
        |p, v| p.recording.keystroke_overlay.display_duration = v,
    );
    k.dropdown_row(
        &enc_card,
        "Maximum resolution",
        Some("A recording taller than this is scaled down when it is saved"),
        opts(&[
            (
                snapshotty_config::RecordingMaxResolution::Auto,
                "Keep as recorded",
            ),
            (
                snapshotty_config::RecordingMaxResolution::Uhd4k,
                "4K (2160p)",
            ),
            (snapshotty_config::RecordingMaxResolution::Qhd1440, "1440p"),
            (snapshotty_config::RecordingMaxResolution::Fhd1080, "1080p"),
            (snapshotty_config::RecordingMaxResolution::Hd720, "720p"),
            (snapshotty_config::RecordingMaxResolution::Sd480, "480p"),
        ]),
        |p| p.recording.recording_max_resolution,
        |p, v| p.recording.recording_max_resolution = v,
    );
    k.dropdown_row(
        &enc_card,
        "Default Output Mode",
        None,
        opts(&[
            (RecordingOutputMode::Video, "Video"),
            (RecordingOutputMode::Gif, "Animated GIF"),
        ]),
        |p| p.recording.recording_output_mode,
        |p, v| p.recording.recording_output_mode = v,
    );
    k.spin_row(
        &enc_card,
        "Zoom transition (s)",
        Some("How long a zoom in Video Studio takes to ease in and out"),
        0.1,
        2.0,
        0.1,
        1,
        |p| p.recording.video_editor_zoom_transition_duration,
        |p, v| p.recording.video_editor_zoom_transition_duration = v,
    );
    k.dropdown_row(
        &enc_card,
        "Video Studio panel",
        Some("Where the cursor, zoom and camera controls sit in Video Studio"),
        opts(&[
            (
                snapshotty_config::VideoEditorAiLayout::Sidebar,
                "Beside the preview",
            ),
            (
                snapshotty_config::VideoEditorAiLayout::Dock,
                "Under the timeline",
            ),
        ]),
        |p| p.recording.video_editor_ai_layout,
        |p, v| p.recording.video_editor_ai_layout = v,
    );
    k.spin_row(
        &enc_card,
        "Frame Rate (FPS)",
        None,
        15.0,
        120.0,
        5.0,
        0,
        |p| f64::from(p.recording.recording_fps),
        |p, v| p.recording.recording_fps = v.round() as u32,
    );
    k.switch_row(
        &enc_card,
        "Record system audio",
        None,
        |p| p.recording.recording_capture_audio,
        |p, v| p.recording.recording_capture_audio = v,
    );
    k.switch_row(
        &enc_card,
        "Record microphone input",
        None,
        |p| p.recording.recording_capture_microphone,
        |p, v| p.recording.recording_capture_microphone = v,
    );
    k.switch_row(
        &enc_card,
        "Enable Studio cursor & click metadata",
        Some("Records editable cursor telemetry for Video Studio auto-zoom & motion blur"),
        |p| p.recording.recording_studio_mode,
        |p, v| p.recording.recording_studio_mode = v,
    );
    k.switch_row(
        &enc_card,
        "Show area border & dim surroundings",
        None,
        |p| p.recording.recording_dim_non_selected_area,
        |p, v| {
            p.recording.recording_dim_non_selected_area = v;
            p.recording.recording_show_area_border = v;
        },
    );
    k.switch_row(
        &enc_card,
        "Show floating controls outside recording area",
        Some("Automatically hides on full-screen recordings so controls are never recorded"),
        |p| p.recording.recording_hover_bar_visible,
        |p, v| p.recording.recording_hover_bar_visible = v,
    );

    let click_card = k.card(&page, Some("Pointer Click Highlight"));
    k.switch_row(
        &click_card,
        "Highlight pointer clicks while recording",
        Some("Draws animated ripple rings around left and right mouse clicks in live recordings"),
        |p| p.recording.recording_highlight_clicks,
        |p, v| p.recording.recording_highlight_clicks = v,
    );
    k.spin_row(
        &click_card,
        "Ripple Size (px)",
        None,
        20.0,
        120.0,
        5.0,
        0,
        |p| p.recording.mouse_highlight.size,
        |p, v| p.recording.mouse_highlight.size = v,
    );
    k.spin_row(
        &click_card,
        "Ripple Count",
        None,
        1.0,
        4.0,
        1.0,
        0,
        |p| f64::from(p.recording.mouse_highlight.ripple_count),
        |p, v| p.recording.mouse_highlight.ripple_count = v.round().clamp(1.0, 4.0) as u32,
    );
    k.spin_row(
        &click_card,
        "Animation Duration (s)",
        None,
        0.2,
        2.0,
        0.1,
        1,
        |p| p.recording.mouse_highlight.animation_duration,
        |p, v| p.recording.mouse_highlight.animation_duration = v,
    );

    let after_card = k.card(&page, Some("After Recording Actions"));
    k.switch_row(
        &after_card,
        "Show in Quick Access",
        None,
        |p| p.capture.after_capture.recording.quick_access,
        |p, v| p.capture.after_capture.recording.quick_access = v,
    );
    k.switch_row(
        &after_card,
        "Save to export directory",
        None,
        |p| p.capture.after_capture.recording.save,
        |p, v| p.capture.after_capture.recording.save = v,
    );
    k.switch_row(
        &after_card,
        "Open Video Editor automatically",
        None,
        |p| p.capture.after_capture.recording.open_annotate,
        |p, v| p.capture.after_capture.recording.open_annotate = v,
    );

    page
}

pub fn annotate(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("annotate");
    let page = k.page(
        "Annotate",
        "Editor tool defaults, text snapping, canvas expansion, and clipboard behavior.",
    );

    let card = k.card(&page, Some("Annotation Studio Defaults"));
    k.dropdown_row(
        &card,
        "When opened with no file",
        Some("What to do if the clipboard holds an image"),
        opts(&[
            (AnnotateClipboardImageBehavior::Ask, "Ask"),
            (
                AnnotateClipboardImageBehavior::LoadAutomatically,
                "Annotate it automatically",
            ),
            (
                AnnotateClipboardImageBehavior::DoNothing,
                "Ignore the clipboard",
            ),
        ]),
        |p| p.annotate.clipboard_image_open_behavior,
        |p, v| p.annotate.clipboard_image_open_behavior = v,
    );
    k.switch_row(
        &card,
        "Close window after dragging out",
        Some("Close Annotation Studio once its Drag button dropped the image somewhere"),
        |p| p.annotate.close_after_drag,
        |p, v| p.annotate.close_after_drag = v,
    );
    k.switch_row(
        &card,
        "Remember last selected tool",
        None,
        |p| p.annotate.remember_last_tool,
        |p, v| p.annotate.remember_last_tool = v,
    );
    k.switch_row(
        &card,
        "Auto-expand canvas to fit annotations",
        None,
        |p| p.annotate.auto_expand_canvas,
        |p, v| p.annotate.auto_expand_canvas = v,
    );
    k.switch_row(
        &card,
        "Snap crop handles to detected UI edges",
        None,
        |p| p.annotate.crop_snap_to_edges,
        |p, v| p.annotate.crop_snap_to_edges = v,
    );
    k.switch_row(
        &card,
        "Snap highlighter strokes to OCR text lines",
        None,
        |p| p.annotate.highlighter_text_snapping,
        |p, v| p.annotate.highlighter_text_snapping = v,
    );

    page
}

pub fn quick_access(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("quick-access");
    let page = k.page(
        "Quick Access",
        "Floating post-capture preview stack position, auto-dismiss, and card actions.",
    );

    let card = k.card(&page, Some("Overlay Stack"));
    k.switch_row(
        &card,
        "Enable Quick Access stack",
        None,
        |p| p.quick_access.enabled,
        |p, v| p.quick_access.enabled = v,
    );
    k.dropdown_row(
        &card,
        "Screen Corner",
        None,
        opts(&[
            (QuickAccessPosition::BottomTrailing, "Bottom Right"),
            (QuickAccessPosition::BottomLeading, "Bottom Left"),
            (QuickAccessPosition::TopTrailing, "Top Right"),
            (QuickAccessPosition::TopLeading, "Top Left"),
        ]),
        |p| p.quick_access.position,
        |p, v| p.quick_access.position = v,
    );
    k.dropdown_row(
        &card,
        "Animation Style",
        None,
        opts(&[
            (QuickAccessAnimationStyle::Slide, "Slide"),
            (QuickAccessAnimationStyle::Scale, "Scale"),
        ]),
        |p| p.quick_access.animation_style,
        |p, v| p.quick_access.animation_style = v,
    );
    k.switch_row(
        &card,
        "Auto-dismiss cards",
        None,
        |p| p.quick_access.auto_dismiss,
        |p, v| p.quick_access.auto_dismiss = v,
    );
    k.spin_row(
        &card,
        "Auto-dismiss delay (s)",
        None,
        2.0,
        60.0,
        1.0,
        0,
        |p| p.quick_access.auto_dismiss_delay,
        |p, v| p.quick_access.auto_dismiss_delay = v,
    );
    k.switch_row(
        &card,
        "Open in file manager after saving",
        None,
        |p| p.quick_access.open_in_finder_after_save,
        |p, v| p.quick_access.open_in_finder_after_save = v,
    );
    k.switch_row(
        &card,
        "Enable drag & drop from Quick Access cards",
        None,
        |p| p.quick_access.drag_drop,
        |p, v| p.quick_access.drag_drop = v,
    );

    let presets = k.card(&page, Some("Optimize Menu Presets"));
    for preset in snapshotty_media::OPTIMIZE_PRESETS {
        k.switch_row(
            &presets,
            preset.label,
            Some("Shown in a card's Optimize menu; automations can use it by its name"),
            move |p| {
                snapshotty_media::enabled_optimize_presets(&p.quick_access.optimize_presets)
                    .iter()
                    .any(|e| e.key == preset.key)
            },
            move |p, on| {
                let mut keys: Vec<String> =
                    snapshotty_media::enabled_optimize_presets(&p.quick_access.optimize_presets)
                        .iter()
                        .map(|e| e.key.to_string())
                        .collect();
                keys.retain(|k| k != preset.key);
                if on {
                    keys.push(preset.key.to_string());
                }
                // Keep the table's order.
                keys.sort_by_key(|k| {
                    snapshotty_media::OPTIMIZE_PRESETS
                        .iter()
                        .position(|p| p.key == k)
                });
                p.quick_access.optimize_presets = keys;
            },
        );
    }

    page
}

pub fn history(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("history");
    let page = k.page(
        "History",
        "Capture History database retention, capacity, and floating panel layout.",
    );

    let card = k.card(&page, Some("Storage & Floating Panel"));
    k.switch_row(
        &card,
        "Record local capture history",
        None,
        |p| p.history.enabled,
        |p, v| p.history.enabled = v,
    );
    k.dropdown_row(
        &card,
        "History panel starts on",
        Some("Which captures the panel shows when it opens"),
        opts(&[
            (None, "All captures"),
            (
                Some(snapshotty_config::CaptureHistoryType::Screenshot),
                "Images",
            ),
            (Some(snapshotty_config::CaptureHistoryType::Video), "Videos"),
            (Some(snapshotty_config::CaptureHistoryType::Gif), "GIFs"),
        ]),
        |p| p.history.default_filter,
        |p, v| p.history.default_filter = v,
    );
    k.spin_row(
        &card,
        "Retention (days)",
        None,
        1.0,
        365.0,
        1.0,
        0,
        |p| f64::from(p.history.retention_days),
        |p, v| p.history.retention_days = v.round() as u32,
    );
    k.spin_row(
        &card,
        "Max Stored Captures",
        None,
        50.0,
        5000.0,
        50.0,
        0,
        |p| f64::from(p.history.max_count),
        |p, v| p.history.max_count = v.round() as u32,
    );
    let k_btn = k.clone();
    k.button_row(
        &card,
        "Open Capture History",
        None,
        "Show History",
        move |_| k_btn.ctx.dispatch(AppAction::ToggleHistory),
    );

    page
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_quick_access_presets_are_the_shared_preset_table() {
        // The config crate cannot see the media crate, so its default list is spelled out there.
        assert_eq!(
            snapshotty_config::Preferences::default()
                .quick_access
                .optimize_presets,
            snapshotty_media::all_optimize_preset_keys()
        );
    }
}
