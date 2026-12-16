//! Snapshotty Desktop Application entry point.
//!
//! Launches the single-instance GTK4 + Wayland daemon/GUI, initializes system tray,
//! global hotkeys, Unix CLI/MCP IPC socket, automation event monitors, overlays,
//! Quick Access stack, Annotation Studio, Video & GIF Studio, History, Cloud, and Settings.

use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_app::annotate_ui::AnnotateWindowManager;
use snapshotty_app::backend::{DisplayBackend, GlobalHotkeyManager, ScreenRecordingManager};
use snapshotty_app::design_system::install_liquid_glass_css;
use snapshotty_app::history::{CloudUploadHistoryWindow, HistoryFloatingPanel};
use snapshotty_app::ipc::{
    CliIpcServer, execute_automation_sync, recipe_import, route_deeplink,
    start_automation_event_monitors,
};
use snapshotty_app::onboarding_ui::{
    present_crash_report_if_needed, present_onboarding, present_whats_new,
};
use snapshotty_app::overlays::OverlayCoordinator;
use snapshotty_app::overlays::common::run_blocking;
use snapshotty_app::preferences_ui::PreferencesWindowManager;
use snapshotty_app::preferences_ui::ui_kit::confirm;
use snapshotty_app::quick_access::{QuickAccessController, QuickAccessPinManager};
use snapshotty_app::state::{AppAction, AppContext, RecordingStartMode};
use snapshotty_app::tray::SystemTrayHandle;
use snapshotty_app::video_editor_ui::VideoEditorWindowManager;
use snapshotty_automations::AutomationInvocation;
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::{
    HelloRequest, PROTOCOL_VERSION, WireRequest, WireResponse, read_frame, write_frame,
};
use std::env;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/');
        if is_unreserved {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn forward_args_to_running_daemon(args: &[String]) -> bool {
    let socket_path = SnapshottyPaths::resolve().cli_socket_path();
    let Ok(mut stream) = UnixStream::connect(&socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let hello = WireRequest {
        id: 1,
        method: "hello".to_string(),
        params: serde_json::to_value(HelloRequest {
            protocol_version: PROTOCOL_VERSION.to_string(),
            client_pid: std::process::id(),
            client_name: Some("snapshotty-gui".to_string()),
        })
        .unwrap_or_default(),
    };
    if write_frame(&mut stream, &hello).is_err() {
        return false;
    }
    let Ok(hello_resp) = read_frame::<_, WireResponse>(&mut stream) else {
        return false;
    };
    if hello_resp.error.is_some() {
        return false;
    }

    let mut next_id = 2u64;
    let mut send_deeplink = |url: &str| {
        let req = WireRequest {
            id: next_id,
            method: "ui.deeplink".to_string(),
            params: serde_json::json!({ "url": url }),
        };
        next_id += 1;
        if write_frame(&mut stream, &req).is_ok() {
            let _ = read_frame::<_, WireResponse>(&mut stream);
        }
    };

    let mut handled_any = false;
    for arg in args.iter().skip(1) {
        if arg == "--daemon" || arg == "--launched-by-cli" {
            handled_any = true;
            continue;
        }
        if arg.starts_with("snapshotty://") || arg.starts_with("snapshotty:") {
            send_deeplink(arg);
            handled_any = true;
            continue;
        }
        let path = PathBuf::from(arg);
        if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let encoded = percent_encode_query_value(&path.to_string_lossy());
            let route = if matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm" | "gif") {
                format!("snapshotty://open/video-editor?file={encoded}")
            } else {
                format!("snapshotty://open/annotate?file={encoded}")
            };
            send_deeplink(&route);
            handled_any = true;
        }
    }
    if !handled_any {
        send_deeplink("snapshotty://settings");
    }
    true
}

fn dispatch_initial_args(ctx: &AppContext, args: &[String]) {
    let mut had_explicit = false;
    let is_daemon = args
        .iter()
        .any(|a| a == "--daemon" || a == "--launched-by-cli");
    for arg in args.iter().skip(1) {
        if arg == "--daemon" || arg == "--launched-by-cli" {
            continue;
        }
        if arg.starts_with("snapshotty://") || arg.starts_with("snapshotty:") {
            had_explicit = true;
            let _ = route_deeplink(ctx, arg);
            continue;
        }
        let path = PathBuf::from(arg);
        if path.is_file() {
            had_explicit = true;
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm" | "gif") {
                ctx.dispatch(AppAction::OpenVideoEditor {
                    path: Some(path),
                    quick_access_id: None,
                });
            } else {
                ctx.dispatch(AppAction::OpenAnnotate {
                    path: Some(path),
                    quick_access_id: None,
                });
            }
        }
    }
    if !had_explicit && !is_daemon && ctx.prefs().history.open_on_launch {
        ctx.dispatch(AppAction::ToggleHistory);
    }
}

fn main() {
    let raw_args: Vec<String> = env::args().collect();

    // If a live daemon already owns the IPC socket, forward URIs/activation and exit cleanly.
    if forward_args_to_running_daemon(&raw_args) {
        return;
    }

    let app = gtk4::Application::builder()
        .application_id("app.snapshotty.Snapshotty")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let args_on_activate = raw_args.clone();
    app.connect_activate(move |gtk_app| {
        let _hold = gtk_app.hold();

        let ctx = match AppContext::initialize() {
            Ok(c) => c,
            Err(err) => {
                eprintln!("Snapshotty initialization failed: {err}");
                gtk_app.quit();
                return;
            }
        };

        install_liquid_glass_css(ctx.is_dark_mode(), ctx.prefs().general.use_liquid_glass);

        let display = DisplayBackend::new(ctx.clone());
        let recorder = ScreenRecordingManager::new(ctx.clone(), display.clone());
        let hotkeys = GlobalHotkeyManager::new(ctx.clone());
        hotkeys.start();

        let tray = SystemTrayHandle::spawn(ctx.clone()).ok();
        let ipc = CliIpcServer::spawn(ctx.clone(), display.clone(), recorder.clone()).ok();
        start_automation_event_monitors(ctx.clone(), display.clone(), recorder.clone());

        let overlays =
            OverlayCoordinator::new(gtk_app, ctx.clone(), display.clone(), recorder.clone());
        let pin_mgr = QuickAccessPinManager::new(gtk_app, ctx.clone());
        let qa_ctrl = QuickAccessController::new(gtk_app, ctx.clone(), pin_mgr.clone());
        let history_panel = HistoryFloatingPanel::new(gtk_app, ctx.clone(), pin_mgr.clone());
        let cloud_window = CloudUploadHistoryWindow::new(gtk_app, ctx.clone());
        let annotate_mgr = AnnotateWindowManager::new(gtk_app, ctx.clone(), pin_mgr.clone());
        let video_mgr = VideoEditorWindowManager::new(gtk_app, ctx.clone());
        let prefs_mgr =
            PreferencesWindowManager::new(gtk_app, ctx.clone(), display.clone(), hotkeys.clone());

        // Apply "keep history for N days / maximum items" at startup and then hourly.
        {
            let ctx_r = ctx.clone();
            run_blocking(move || ctx_r.run_history_retention(), |()| {});
            let ctx_t = ctx.clone();
            glib::timeout_add_seconds_local(3600, move || {
                let ctx_r = ctx_t.clone();
                run_blocking(move || ctx_r.run_history_retention(), |()| {});
                glib::ControlFlow::Continue
            });
        }

        // The daily "is there a newer release" check, only when the user turned it on.
        {
            let ctx_up = ctx.clone();
            run_blocking(
                move || snapshotty_app::updates::check_if_due(&ctx_up),
                |()| {},
            );
        }

        // Footage of a recording that was cut short by a crash or a kill is offered back.
        snapshotty_app::recovery_ui::check_for_stranded_recordings(ctx.clone(), recorder.clone());

        // An out-of-date GNOME extension keeps running after an app update (and old copies lack the
        // caller check), so say so once per bundled version.
        if snapshotty_app::preferences_ui::sys_integration::is_gnome() {
            use snapshotty_app::preferences_ui::sys_integration as sys;
            let ctx_probe = ctx.clone();
            let display_probe = display.clone();
            let ctx_notice = ctx.clone();
            run_blocking(
                move || {
                    let health = sys::classify_extension(
                        sys::installed_extension_metadata_version(),
                        display_probe.shell_extension_version().as_deref(),
                    );
                    let key = format!("extension-update:{}", sys::BUNDLED_EXTENSION_VERSION);
                    let already_told = ctx_probe
                        .seen_feature_intros
                        .read()
                        .is_ok_and(|seen| seen.contains(&key));
                    (health, key, already_told)
                },
                move |(health, key, already_told)| {
                    let Some(advice) = health.advice().filter(|_| !already_told) else {
                        return;
                    };
                    if !health.needs_attention() {
                        return;
                    }
                    ctx_notice.dispatch(AppAction::ShowToast {
                        title: "GNOME extension needs attention".into(),
                        body: Some(format!("{advice} (Settings → Permissions)")),
                        is_error: true,
                    });
                    if let Ok(mut seen) = ctx_notice.seen_feature_intros.write() {
                        seen.insert(key);
                    }
                    ctx_notice.save_portal_tokens();
                },
            );
        }

        let mut rx = ctx.action_tx.subscribe();
        let app_c = gtk_app.clone();
        let ctx_c = ctx.clone();
        let disp_c = display.clone();
        let rec_c = recorder.clone();
        let overlays_c = overlays.clone();
        let qa_c = qa_ctrl.clone();
        let pin_c = pin_mgr.clone();
        let hist_c = history_panel.clone();
        let cloud_c = cloud_window.clone();
        let ann_c = annotate_mgr.clone();
        let vid_c = video_mgr.clone();
        let prefs_c = prefs_mgr.clone();

        let mut quit_pending = false;
        glib::timeout_add_local(Duration::from_millis(16), move || {
            loop {
                match rx.try_recv() {
                    Ok(action) => match action {
                        AppAction::CaptureFullscreen { delayed } => {
                            overlays_c.handle_capture_fullscreen(delayed);
                        }
                        AppAction::CaptureArea {
                            initial_window_mode,
                            inline_annotate,
                            delayed,
                            via_toolbar,
                        } => {
                            overlays_c.handle_capture_area(
                                initial_window_mode,
                                inline_annotate,
                                delayed,
                                via_toolbar,
                            );
                        }
                        AppAction::CaptureRepeatArea => overlays_c.handle_capture_repeat(),
                        AppAction::CaptureActiveWindow => overlays_c.handle_capture_active_window(),
                        AppAction::CaptureScrolling => overlays_c.handle_capture_scrolling(),
                        AppAction::CaptureOcr { translate } => {
                            overlays_c.handle_capture_ocr(translate);
                        }
                        AppAction::CaptureSmartElement => {
                            overlays_c.handle_capture_smart_element();
                        }
                        AppAction::CaptureObjectCutout => overlays_c.handle_capture_cutout(),
                        AppAction::PickColor => overlays_c.handle_pick_color(),
                        AppAction::MeasureScreen => overlays_c.handle_measure_screen(),
                        AppAction::StartRecording { mode } => {
                            overlays_c.handle_start_recording_ui(mode);
                        }
                        AppAction::ToggleRecordingShortcut => {
                            if ctx_c.is_recording.load(std::sync::atomic::Ordering::SeqCst) {
                                ctx_c.dispatch(AppAction::StopRecording);
                            } else {
                                overlays_c.handle_start_recording_ui(RecordingStartMode::Area);
                            }
                        }
                        AppAction::PauseResumeRecording => {
                            // Pausing talks to the capture backend and can take seconds.
                            let rec_w = rec_c.clone();
                            let ov = overlays_c.clone();
                            run_blocking(
                                move || rec_w.toggle_pause().map(|_| ()).map_err(|e| e.to_string()),
                                move |res| {
                                    if let Err(msg) = res {
                                        ov.show_toast(
                                            "Could not pause or resume",
                                            Some(&msg),
                                            true,
                                        );
                                    }
                                },
                            );
                        }
                        AppAction::ToggleRecordingPen => overlays_c.handle_toggle_recording_pen(),
                        AppAction::RestartRecording => {
                            let rec_w = rec_c.clone();
                            let ov = overlays_c.clone();
                            run_blocking(
                                move || rec_w.restart().map(|_| ()).map_err(|e| e.to_string()),
                                move |res| {
                                    if let Err(msg) = res {
                                        ov.show_toast(
                                            "Could not restart recording",
                                            Some(&msg),
                                            true,
                                        );
                                    }
                                },
                            );
                        }
                        AppAction::CancelDeleteRecording => {
                            overlays_c.recording_hud().dismiss_live_toolbar();
                            let rec_w = rec_c.clone();
                            let ov = overlays_c.clone();
                            run_blocking(
                                move || rec_w.cancel_and_trash().map_err(|e| e.to_string()),
                                move |res| {
                                    if let Err(msg) = res {
                                        ov.show_toast(
                                            "Could not discard recording",
                                            Some(&msg),
                                            true,
                                        );
                                    }
                                },
                            );
                        }
                        AppAction::StopRecording => {
                            overlays_c.recording_hud().dismiss_live_toolbar();
                            let rec_w = rec_c.clone();
                            let ov = overlays_c.clone();
                            run_blocking(
                                move || rec_w.stop(None).map(|_| ()).map_err(|e| e.to_string()),
                                move |res| {
                                    // A stop with nothing recording (a second click, a stale link) is not an error.
                                    if let Err(msg) = res
                                        && !msg.contains("No active recording")
                                    {
                                        ov.show_toast("Could not save recording", Some(&msg), true);
                                    }
                                },
                            );
                        }
                        AppAction::OpenAnnotate {
                            path,
                            quick_access_id,
                        } => ann_c.open_file(path, quick_access_id),
                        AppAction::OpenCombine { files } => ann_c.open_combine(files),
                        AppAction::OpenVideoEditor {
                            path,
                            quick_access_id,
                        } => vid_c.open_file(path, quick_access_id),
                        AppAction::OpenCloudUploads => cloud_c.present(),
                        AppAction::ToggleHistory => hist_c.toggle(),
                        AppAction::ToggleShortcutOverlay => {
                            overlays_c.handle_toggle_shortcut_overlay();
                        }
                        AppAction::OpenPreferences { tab } => prefs_c.present(tab.as_deref()),
                        AppAction::OpenOnboarding { force } => {
                            present_onboarding(&app_c, ctx_c.clone(), force);
                        }
                        AppAction::OpenWhatsNew => present_whats_new(&app_c, ctx_c.clone()),
                        AppAction::OpenCrashReport => {
                            present_crash_report_if_needed(&app_c, ctx_c.clone());
                        }
                        AppAction::OpenAutomationCanvas { automation_id } => {
                            prefs_c.open_automation_canvas(automation_id);
                        }
                        AppAction::RunAutomation {
                            ref_str,
                            files,
                            external,
                        } => {
                            let ctx_bg = ctx_c.clone();
                            let disp_bg = disp_c.clone();
                            let rec_bg = rec_c.clone();
                            let inv = if external {
                                AutomationInvocation::UrlScheme
                            } else {
                                AutomationInvocation::Hotkey
                            };
                            run_blocking(
                                move || {
                                    execute_automation_sync(
                                        &ctx_bg, &disp_bg, &rec_bg, &ref_str, files, inv,
                                    )
                                },
                                {
                                    let ov = overlays_c.clone();
                                    move |res: Result<
                                        snapshotty_proto::CliAutomationRunResult,
                                        snapshotty_proto::CliError,
                                    >| {
                                        if let Err(err) = res {
                                            ov.show_toast(
                                                "Automation stopped",
                                                Some(&err.message),
                                                true,
                                            );
                                        }
                                    }
                                },
                            );
                        }
                        AppAction::ShowFileAutomationPicker { files } => {
                            overlays_c.prompt_automation_picker(files);
                        }
                        AppAction::ImportAutomationUrl { url } => {
                            recipe_import::request_import(&ctx_c, &overlays_c, &url);
                        }
                        AppAction::ConfirmDiscardRecording { restart } => {
                            if ctx_c.is_recording.load(std::sync::atomic::Ordering::SeqCst) {
                                let ctx_d = ctx_c.clone();
                                confirm(
                                    None,
                                    if restart {
                                        "Restart recording?"
                                    } else {
                                        "Discard recording?"
                                    },
                                    "The footage recorded so far will be deleted.",
                                    if restart { "Restart" } else { "Discard" },
                                    move || {
                                        ctx_d.dispatch(if restart {
                                            AppAction::RestartRecording
                                        } else {
                                            AppAction::CancelDeleteRecording
                                        });
                                    },
                                );
                            }
                        }
                        AppAction::ShowQuickAccessCard {
                            id,
                            path,
                            is_video,
                            is_gif,
                        } => {
                            if ctx_c.prefs().quick_access.enabled {
                                qa_c.enqueue_capture_with_id(id, path, is_video, is_gif);
                            }
                        }
                        AppAction::QuickAccessEditing { id, editing } => {
                            qa_c.mark_editing(id, editing);
                        }
                        AppAction::QuickAccessRefresh { id, path } => {
                            qa_c.refresh_card(id, path);
                        }
                        AppAction::PostCaptureCompleted {
                            path,
                            is_video,
                            is_gif,
                            pin_to_screen,
                            skip_quick_access,
                        } => {
                            if pin_to_screen && !is_video && !is_gif {
                                let _ = pin_c.pin_image(&path);
                            }
                            let prefs_now = ctx_c.prefs();
                            if !skip_quick_access && prefs_now.quick_access.enabled {
                                let _ = qa_c.enqueue_capture(path, is_video, is_gif);
                            }
                            if let Some(t) = tray.as_ref() {
                                t.refresh();
                            }
                        }
                        AppAction::ShowToast {
                            title,
                            body,
                            is_error,
                        } => overlays_c.show_toast(&title, body.as_deref(), is_error),
                        AppAction::CancelOverlay => overlays_c.cancel_active_overlays(),
                        AppAction::Quit => {
                            if ctx_c.is_recording.load(std::sync::atomic::Ordering::SeqCst)
                                && !quit_pending
                            {
                                // Finish the recording first so the file is playable. A second Quit
                                // (or the timer below) quits regardless.
                                quit_pending = true;
                                let rec_w = rec_c.clone();
                                let ctx_q = ctx_c.clone();
                                run_blocking(
                                    move || {
                                        let _ = rec_w.stop(None);
                                    },
                                    move |()| ctx_q.dispatch(AppAction::Quit),
                                );
                                let ctx_f = ctx_c.clone();
                                glib::timeout_add_local_once(Duration::from_secs(20), move || {
                                    ctx_f.dispatch(AppAction::Quit);
                                });
                            } else {
                                if let Some(t) = tray.as_ref() {
                                    t.shutdown();
                                }
                                let _ = ipc.as_ref();
                                ctx_c.shutdown();
                                app_c.quit();
                            }
                        }
                    },
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            glib::ControlFlow::Continue
        });

        let is_daemon = args_on_activate
            .iter()
            .any(|a| a == "--daemon" || a == "--launched-by-cli");
        {
            let ctx_sd = ctx.clone();
            gtk_app.connect_shutdown(move |_| {
                ctx_sd.shutdown();
            });
            let ctx_sig = ctx.clone();
            glib::unix_signal_add_local(libc::SIGTERM, move || {
                ctx_sig.dispatch(AppAction::Quit);
                glib::ControlFlow::Break
            });
            let ctx_int = ctx.clone();
            glib::unix_signal_add_local(libc::SIGINT, move || {
                ctx_int.dispatch(AppAction::Quit);
                glib::ControlFlow::Break
            });
            let ctx_hup = ctx.clone();
            glib::unix_signal_add_local(libc::SIGHUP, move || {
                ctx_hup.dispatch(AppAction::Quit);
                glib::ControlFlow::Break
            });
        }
        if !is_daemon {
            present_crash_report_if_needed(gtk_app, ctx.clone());
            present_onboarding(gtk_app, ctx.clone(), false);
        }
        dispatch_initial_args(&ctx, &args_on_activate);
        let _ = &_hold;
    });

    app.run_with_args::<&str>(&[]);
}
