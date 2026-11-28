//! Core Settings Tabs: General, Menu Bar, Capture, Recording, Annotate, Quick Access, History.

use super::sys_integration::{autostart_enabled, set_autostart, set_url_scheme_handler};
use super::ui_kit::{TabEnv, apply_theme, opts};
use crate::state::AppAction;
use snapshotty_config::{
    AnnotateClipboardImageBehavior, AppearanceMode, ClipboardImageContentOption,
    HistoryPanelPosition, ImageFormatOption, MagnifierSizeOption, MenuBarIconStyle,
    MenuBarItemKind, QuickAccessAnimationStyle, QuickAccessPosition, RecordingOutputMode,
    VideoFormat, VideoQuality,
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
    k.switch_row(
        &app_card,
        "Liquid Glass surfaces",
        Some("Translucent blurred HUD pills & panels"),
        |p| p.general.use_liquid_glass,
        |p, v| p.general.use_liquid_glass = v,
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

    page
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
        "Paste clipboard image behavior",
        None,
        opts(&[
            (AnnotateClipboardImageBehavior::Ask, "Ask"),
            (
                AnnotateClipboardImageBehavior::LoadAutomatically,
                "Load Automatically",
            ),
            (AnnotateClipboardImageBehavior::DoNothing, "Do Nothing"),
        ]),
        |p| p.annotate.clipboard_image_open_behavior,
        |p, v| p.annotate.clipboard_image_open_behavior = v,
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
    k.switch_row(
        &card,
        "Close window after dragging to drop",
        None,
        |p| p.annotate.close_after_drag,
        |p, v| p.annotate.close_after_drag = v,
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
        "Floating Panel Position",
        None,
        opts(&[
            (HistoryPanelPosition::TopCenter, "Top Center"),
            (HistoryPanelPosition::Center, "Center"),
            (HistoryPanelPosition::BottomCenter, "Bottom Center"),
        ]),
        |p| p.history.floating_position,
        |p, v| p.history.floating_position = v,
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
