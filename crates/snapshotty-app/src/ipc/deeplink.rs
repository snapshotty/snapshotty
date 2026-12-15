//! `snapshotty://` URL scheme routing across capture, recording, editors, settings, and automations.

use crate::state::{AppAction, AppContext, RecordingStartMode};
use snapshotty_proto::{CliError, CliErrorCode};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Routes a `snapshotty://...` deep link into [`AppAction`] dispatches on `ctx`.
///
/// Security invariant: `snapshotty://automation/run` NEVER accepts external `file=` query parameters.
pub fn route_deeplink(ctx: &AppContext, raw_url: &str) -> Result<(), CliError> {
    let trimmed = raw_url.trim();
    let without_scheme = trimmed
        .strip_prefix("snapshotty://")
        .or_else(|| trimmed.strip_prefix("snapshotty:"))
        .ok_or_else(|| {
            CliError::new(
                CliErrorCode::InvalidArguments,
                format!("Unsupported URL scheme in '{trimmed}' (expected snapshotty://)"),
            )
        })?;

    let (path_part, query_part) = match without_scheme.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (without_scheme, None),
    };
    let clean_path = path_part.trim_matches('/');
    let query = parse_query(query_part.unwrap_or(""));

    match clean_path {
        "capture/area" => ctx.dispatch(AppAction::CaptureArea {
            initial_window_mode: false,
            inline_annotate: false,
            delayed: false,
            via_toolbar: false,
        }),
        "capture/toolbar" => ctx.dispatch(AppAction::CaptureArea {
            initial_window_mode: false,
            inline_annotate: false,
            delayed: false,
            via_toolbar: true,
        }),
        "capture/area-annotate" | "capture/annotate" => ctx.dispatch(AppAction::CaptureArea {
            initial_window_mode: false,
            inline_annotate: true,
            delayed: false,
            via_toolbar: false,
        }),
        "capture/fullscreen" => ctx.dispatch(AppAction::CaptureFullscreen { delayed: false }),
        "capture/delayed" | "capture/delayed-area" => ctx.dispatch(AppAction::CaptureArea {
            initial_window_mode: false,
            inline_annotate: false,
            delayed: true,
            via_toolbar: false,
        }),
        "capture/delayed-fullscreen" => {
            ctx.dispatch(AppAction::CaptureFullscreen { delayed: true })
        }
        "capture/window" => ctx.dispatch(AppAction::CaptureActiveWindow),
        "capture/scrolling" => ctx.dispatch(AppAction::CaptureScrolling),
        "capture/ocr" => ctx.dispatch(AppAction::CaptureOcr { translate: false }),
        "capture/translate" => ctx.dispatch(AppAction::CaptureOcr { translate: true }),
        "capture/smart-element" => ctx.dispatch(AppAction::CaptureSmartElement),
        "capture/object" | "capture/cutout" => ctx.dispatch(AppAction::CaptureObjectCutout),
        "capture/previous" => ctx.dispatch(AppAction::CaptureRepeatArea),

        "record/area" => ctx.dispatch(AppAction::StartRecording {
            mode: RecordingStartMode::Area,
        }),
        "record/window" => ctx.dispatch(AppAction::StartRecording {
            mode: RecordingStartMode::Window,
        }),
        "record/screen" | "record/fullscreen" => ctx.dispatch(AppAction::StartRecording {
            mode: RecordingStartMode::Screen,
        }),
        "record/stop" => ctx.dispatch(AppAction::StopRecording),
        "record/toggle" => ctx.dispatch(AppAction::ToggleRecordingShortcut),
        "record/pause" => ctx.dispatch(AppAction::PauseResumeRecording),
        "record/pen" => ctx.dispatch(AppAction::ToggleRecordingPen),
        // Links can come from any web page: deleting footage needs an explicit confirmation.
        "record/restart" => ctx.dispatch(AppAction::ConfirmDiscardRecording { restart: true }),
        "record/cancel" => ctx.dispatch(AppAction::ConfirmDiscardRecording { restart: false }),

        "pick-color" | "color-picker" => ctx.dispatch(AppAction::PickColor),
        "ruler" | "measure" => ctx.dispatch(AppAction::MeasureScreen),

        "open/annotate" => {
            let path = query
                .get("file")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            ctx.dispatch(AppAction::OpenAnnotate {
                path,
                quick_access_id: None,
            });
        }
        "open/combine" => {
            let files = query
                .get("files")
                .map(|s| {
                    s.split(',')
                        .filter(|p| !p.trim().is_empty())
                        .map(|p| PathBuf::from(p.trim()))
                        .collect()
                })
                .unwrap_or_default();
            ctx.dispatch(AppAction::OpenCombine { files });
        }
        "open/video-editor" | "open/video" => {
            let path = query
                .get("file")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            ctx.dispatch(AppAction::OpenVideoEditor {
                path,
                quick_access_id: None,
            });
        }
        "open/history" => ctx.dispatch(AppAction::ToggleHistory),
        "open/cloud-uploads" | "open/cloud" => ctx.dispatch(AppAction::OpenCloudUploads),
        "open/canvas" => ctx.dispatch(AppAction::OpenAutomationCanvas {
            automation_id: query.get("id").and_then(|s| uuid::Uuid::parse_str(s).ok()),
        }),

        "settings" | "preferences" => {
            let tab = query.get("tab").cloned();
            ctx.dispatch(AppAction::OpenPreferences { tab });
        }
        _ if clean_path.starts_with("settings/") || clean_path.starts_with("preferences/") => {
            let tab = clean_path
                .split_once('/')
                .map(|(_, t)| t.to_string())
                .filter(|t| !t.is_empty());
            ctx.dispatch(AppAction::OpenPreferences { tab });
        }

        "onboarding" => ctx.dispatch(AppAction::OpenOnboarding { force: true }),
        "whats-new" => ctx.dispatch(AppAction::OpenWhatsNew),
        "shortcuts" => ctx.dispatch(AppAction::ToggleShortcutOverlay),
        "cancel" => ctx.dispatch(AppAction::CancelOverlay),

        "automation/run" => {
            if !ctx.prefs().general.url_scheme_enabled {
                return Err(CliError::new(
                    CliErrorCode::Disabled,
                    "Automation URL triggers are disabled in Preferences -> Automations",
                ));
            }
            let reference = query
                .get("id")
                .or_else(|| query.get("name"))
                .or_else(|| query.get("ref"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CliError::new(
                        CliErrorCode::InvalidArguments,
                        "automation/run requires ?name=<name> or ?id=<uuid>",
                    )
                })?;
            // Explicitly strip any `file=` query parameter from untrusted URL invocations.
            ctx.dispatch(AppAction::RunAutomation {
                ref_str: reference,
                files: Vec::new(),
                external: true,
            });
        }
        "automation/import" => {
            if !ctx.prefs().general.url_scheme_enabled {
                return Err(CliError::new(
                    CliErrorCode::Disabled,
                    "Automation URL triggers are disabled in Preferences -> Automations",
                ));
            }
            let payload = query
                .get("recipe")
                .or_else(|| query.get("url"))
                .cloned()
                .ok_or_else(|| {
                    CliError::new(
                        CliErrorCode::InvalidArguments,
                        "automation/import requires ?recipe=... or ?url=...",
                    )
                })?;
            ctx.dispatch(AppAction::ImportAutomationUrl { url: payload });
        }

        other => {
            return Err(CliError::new(
                CliErrorCode::TargetNotFound,
                format!("Unknown Snapshotty URL route '{other}'"),
            ));
        }
    }

    Ok(())
}

fn parse_query(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(input: &str) -> String {
    let plus_fixed = input.replace('+', " ");
    let bytes = plus_fixed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 3 <= bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_encoded_names_and_paths() {
        let q = parse_query("name=Quick%20Copy&file=%2Fetc%2Fpasswd");
        assert_eq!(q.get("name").map(String::as_str), Some("Quick Copy"));
        assert_eq!(q.get("file").map(String::as_str), Some("/etc/passwd"));
    }
}
