//! Offers back recordings that were never saved because the app died while recording.

use crate::backend::ScreenRecordingManager;
use crate::backend::recovery::{self, StrandedRecording};
use crate::overlays::common::run_blocking;
use crate::state::{AppAction, AppContext};
use snapshotty_core::{CaptureKind, CaptureNamingContext, CaptureOutputNaming, SnapshottyPaths};
use snapshotty_db::{CaptureHistoryType, TempCaptureManager};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Looks for unsaved recordings in the background and, if there are any, asks what to do with them.
pub fn check_for_stranded_recordings(ctx: Arc<AppContext>, recorder: Arc<ScreenRecordingManager>) {
    let root = ctx.paths.recording_processing_dir();
    let live = recorder.active_staging_dir();
    run_blocking(
        move || {
            let found = recovery::scan(&root, live.as_deref());
            // Footage left by a recorder helper that survived the crash must be finalized first.
            for rec in &found.recoverable {
                recovery::stop_orphaned_encoders(&rec.dir);
            }
            for dir in &found.empty_dirs {
                let _ = std::fs::remove_dir(dir);
            }
            // Probing again after the helpers stopped gives the final lengths.
            recovery::scan(&root, live.as_deref()).recoverable
        },
        move |recordings| {
            if !recordings.is_empty() && !ctx.is_recording.load(std::sync::atomic::Ordering::SeqCst)
            {
                ask(ctx, recordings);
            }
        },
    );
}

fn ask(ctx: Arc<AppContext>, recordings: Vec<StrandedRecording>) {
    let count = recordings.len();
    let list = recordings
        .iter()
        .take(8)
        .map(StrandedRecording::describe)
        .collect::<Vec<_>>()
        .join("\n");
    let more = if count > 8 {
        format!("\n… and {} more", count - 8)
    } else {
        String::new()
    };
    let dialog = gtk4::AlertDialog::builder()
        .modal(false)
        .message(if count == 1 {
            "Snapshotty found an unfinished recording".to_string()
        } else {
            format!("Snapshotty found {count} unfinished recordings")
        })
        .detail(format!(
            "Snapshotty closed before {} saved. The footage is still on disk:\n\n{list}{more}\n\n\
             Cursor and click data for the Video Studio is lost, but the video and audio are kept.",
            if count == 1 {
                "this recording was"
            } else {
                "these recordings were"
            },
        ))
        .buttons(["Later", "Move to Trash", "Recover"])
        .cancel_button(0)
        .default_button(2)
        .build();
    dialog.choose(
        gtk4::Window::NONE,
        gtk4::gio::Cancellable::NONE,
        move |choice| match choice {
            Ok(2) => recover_all(ctx, recordings),
            Ok(1) => trash_all(ctx, recordings),
            _ => {}
        },
    );
}

fn recover_all(ctx: Arc<AppContext>, recordings: Vec<StrandedRecording>) {
    let ctx_work = ctx.clone();
    run_blocking(
        move || {
            recordings
                .iter()
                .map(|rec| recover_into_library(&ctx_work, rec).map_err(|e| format!("{e:#}")))
                .collect::<Vec<_>>()
        },
        move |results| {
            let saved = results.iter().filter(|r| r.is_ok()).count();
            let failed: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
            if saved > 0 {
                ctx.dispatch(AppAction::ShowToast {
                    title: format!(
                        "Recovered {saved} recording{}",
                        if saved == 1 { "" } else { "s" }
                    ),
                    body: None,
                    is_error: false,
                });
            }
            if let Some(first) = failed.first() {
                ctx.dispatch(AppAction::ShowToast {
                    title: format!("{} recording(s) could not be recovered", failed.len()),
                    body: Some(format!("{first}. The footage was kept.")),
                    is_error: true,
                });
            }
        },
    );
}

fn trash_all(ctx: Arc<AppContext>, recordings: Vec<StrandedRecording>) {
    run_blocking(
        move || {
            recordings
                .iter()
                .filter(|rec| recovery::trash_path(&rec.dir).is_err())
                .count()
        },
        move |failed| {
            ctx.dispatch(AppAction::ShowToast {
                title: if failed == 0 {
                    "Moved to the Trash".into()
                } else {
                    format!("{failed} folder(s) could not be moved to the Trash")
                },
                body: None,
                is_error: failed > 0,
            });
        },
    );
}

/// Turns stranded footage back into a saved recording: the file goes to the export folder, into the
/// history and onto a Quick Access card, and the staging folder is removed.
pub fn recover_into_library(ctx: &AppContext, rec: &StrandedRecording) -> anyhow::Result<PathBuf> {
    let prefs = ctx.prefs();
    let dir = ctx
        .paths
        .export_dir_for(&prefs.general.export_location, true);
    SnapshottyPaths::ensure_dir(&dir)?;
    let naming = CaptureNamingContext {
        kind: Some(CaptureKind::Recording),
        app_name: None,
        window_title: None,
        timestamp: Some(rec.modified.into()),
    };
    let stem =
        CaptureOutputNaming::render_relative_stem(&prefs.capture.recording_template, &naming);
    let out = CaptureOutputNaming::make_unique_file_path(&dir, &stem, rec.output_extension());

    recovery::recover(rec, &out)?;

    let info = snapshotty_video::MediaProbeInfo::probe(&out).ok();
    let (width, height, seconds) = info.map_or((None, None, Some(rec.duration_seconds)), |p| {
        (
            Some(p.natural_size.width.round() as u32),
            Some(p.natural_size.height.round() as u32),
            Some(p.duration_seconds),
        )
    });
    if let Some(record) =
        ctx.record_history(&out, CaptureHistoryType::Video, width, height, seconds)
        && let Some(frame) = crate::backend::recorder::extract_first_video_frame(&out)
    {
        let _ = ctx.thumbnails.generate_from_image(
            record.id,
            &image::DynamicImage::ImageRgba8(frame),
            Some(&ctx.history_store),
        );
    }
    clean_up(ctx, &rec.dir);
    ctx.dispatch(AppAction::PostCaptureCompleted {
        path: out.clone(),
        is_video: true,
        is_gif: false,
        pin_to_screen: false,
        skip_quick_access: false,
    });
    Ok(out)
}

fn clean_up(ctx: &AppContext, dir: &Path) {
    let _ = TempCaptureManager::delete_recording_processing_directory(dir, &ctx.paths);
}
