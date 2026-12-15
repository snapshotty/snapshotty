//! Crash-safe recordings and recovery of recordings that were never saved.
//!
//! While a recording runs its footage lives in `Captures/RecordingProcessing/<id>/`. The GStreamer
//! and FFmpeg recorders write fragmented MP4/MOV there, which stays playable if the app dies, and
//! [`finalize_fragmented`] turns it into a normal file when the recording ends. If the app was
//! killed, crashed or lost power, the next start finds the leftovers with [`scan`] and offers them
//! back with [`recover`].

use super::gnome_screencast::join_and_finalize;
use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// Footage shorter than this is not worth offering back.
const MIN_RECOVERABLE_SECONDS: f64 = 0.3;

/// What a leftover staging folder holds.
#[derive(Debug, Clone, PartialEq)]
pub enum StrandedFootage {
    /// One fragmented recording written by the GStreamer or FFmpeg recorder.
    Single(PathBuf),
    /// Segments written by the GNOME Shell recorder, in recording order, with optional audio.
    Segments {
        video: Vec<PathBuf>,
        audio: Vec<PathBuf>,
    },
}

/// A staging folder with footage that can be turned back into a recording.
#[derive(Debug, Clone, PartialEq)]
pub struct StrandedRecording {
    pub dir: PathBuf,
    pub footage: StrandedFootage,
    pub duration_seconds: f64,
    pub modified: SystemTime,
}

impl StrandedRecording {
    /// File extension the recovered recording is saved with.
    pub fn output_extension(&self) -> &str {
        match &self.footage {
            StrandedFootage::Single(path) => path
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| e.eq_ignore_ascii_case("mov"))
                .map_or("mp4", |_| "mov"),
            StrandedFootage::Segments { video, .. } => video
                .first()
                .and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .filter(|e| e.eq_ignore_ascii_case("mov"))
                .map_or("mp4", |_| "mov"),
        }
    }

    /// One line for the recovery dialog, like `Today 18:18 · 3 min 12 s`.
    pub fn describe(&self) -> String {
        let when: chrono::DateTime<chrono::Local> = self.modified.into();
        let secs = self.duration_seconds.round() as u64;
        let length = if secs >= 60 {
            format!("{} min {} s", secs / 60, secs % 60)
        } else {
            format!("{secs} s")
        };
        format!("{} · {length}", when.format("%b %-d, %H:%M"))
    }
}

/// Result of looking through the staging folder.
#[derive(Debug, Default)]
pub struct StagingScan {
    pub recoverable: Vec<StrandedRecording>,
    /// Folders with nothing in them; safe to remove.
    pub empty_dirs: Vec<PathBuf>,
}

/// Looks through `staging_root` (`Captures/RecordingProcessing`) for footage left behind. The
/// folder of a recording that is running right now (`live`) is skipped.
pub fn scan(staging_root: &Path, live: Option<&Path>) -> StagingScan {
    let mut result = StagingScan::default();
    let Ok(entries) = fs::read_dir(staging_root) else {
        return result;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || live.is_some_and(|l| l == dir) {
            continue;
        }
        let files: Vec<PathBuf> = fs::read_dir(&dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .collect()
            })
            .unwrap_or_default();
        if files.is_empty() {
            result.empty_dirs.push(dir);
            continue;
        }
        if let Some(rec) = classify(&dir, &files) {
            result.recoverable.push(rec);
        }
    }
    result.recoverable.sort_by_key(|r| r.modified);
    result
}

fn classify(dir: &Path, files: &[PathBuf]) -> Option<StrandedRecording> {
    let modified = fs::metadata(dir)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);

    // GStreamer / FFmpeg recorders: one fragmented capture file, or several when the FFmpeg
    // recorder was paused (`capture.mp4`, `capture (part 2).mp4`, …).
    let captures: Vec<PathBuf> = ordered_segments(files, "capture")
        .into_iter()
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mov"))
        })
        .collect();
    if let [path] = captures.as_slice() {
        let duration = probe_duration(path)?;
        return (duration >= MIN_RECOVERABLE_SECONDS).then(|| StrandedRecording {
            dir: dir.to_path_buf(),
            footage: StrandedFootage::Single(path.clone()),
            duration_seconds: duration,
            modified,
        });
    }
    if captures.len() > 1 {
        let probed: Vec<(PathBuf, f64)> = captures
            .into_iter()
            .filter_map(|p| probe_duration(&p).map(|d| (p, d)))
            .filter(|(_, d)| *d > 0.0)
            .collect();
        let duration: f64 = probed.iter().map(|(_, d)| d).sum();
        return (!probed.is_empty() && duration >= MIN_RECOVERABLE_SECONDS).then(|| {
            StrandedRecording {
                dir: dir.to_path_buf(),
                footage: StrandedFootage::Segments {
                    video: probed.into_iter().map(|(p, _)| p).collect(),
                    audio: Vec::new(),
                },
                duration_seconds: duration,
                modified,
            }
        });
    }

    // GNOME Shell recorder: `gnome-area[ (part N)].<ext>` plus `gnome-audio[ (part N)].m4a`.
    let video = ordered_segments(files, "gnome-area");
    let audio = ordered_segments(files, "gnome-audio");
    let video: Vec<(PathBuf, f64)> = video
        .into_iter()
        .filter_map(|p| probe_duration(&p).map(|d| (p, d)))
        .filter(|(_, d)| *d > 0.0)
        .collect();
    let duration: f64 = video.iter().map(|(_, d)| d).sum();
    if video.is_empty() || duration < MIN_RECOVERABLE_SECONDS {
        return None;
    }
    let audio = audio
        .into_iter()
        .filter(|p| probe_duration(p).is_some_and(|d| d > 0.0))
        .collect();
    Some(StrandedRecording {
        dir: dir.to_path_buf(),
        footage: StrandedFootage::Segments {
            video: video.into_iter().map(|(p, _)| p).collect(),
            audio,
        },
        duration_seconds: duration,
        modified,
    })
}

/// Files named `<prefix>.<ext>` or `<prefix> (part N).<ext>`, in recording order.
fn ordered_segments(files: &[PathBuf], prefix: &str) -> Vec<PathBuf> {
    let mut found: Vec<(u32, PathBuf)> = files
        .iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            let rest = name.strip_prefix(prefix)?;
            let index = if rest.starts_with('.') {
                1
            } else {
                let part = rest.strip_prefix(" (part ")?;
                let (n, tail) = part.split_once(')')?;
                if !tail.starts_with('.') {
                    return None;
                }
                n.parse().ok()?
            };
            Some((index, p.clone()))
        })
        .collect();
    found.sort_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, p)| p).collect()
}

fn probe_duration(path: &Path) -> Option<f64> {
    snapshotty_video::MediaProbeInfo::probe(path)
        .ok()
        .map(|p| p.duration_seconds)
}

/// Writes the recovered recording to `out` (its extension must be [`StrandedRecording::output_extension`]).
/// The staging folder is left in place; the caller removes it once the result is safe.
pub fn recover(rec: &StrandedRecording, out: &Path) -> Result<()> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    match &rec.footage {
        StrandedFootage::Single(path) => {
            // Work on a copy so the original stays untouched until the result is verified.
            fs::copy(path, out).context("could not copy the recording")?;
            if let Err(err) = finalize_fragmented(out) {
                tracing::warn!("recovered recording kept fragmented: {err:#}");
            }
            Ok(())
        }
        StrandedFootage::Segments { video, audio } => {
            // join_and_finalize removes its inputs on success; hand it copies.
            let work = rec.dir.join("recovery-work");
            fs::create_dir_all(&work)?;
            let copy_all = |files: &[PathBuf]| -> Result<Vec<PathBuf>> {
                files
                    .iter()
                    .map(|p| {
                        let dst = work.join(p.file_name().ok_or_else(|| anyhow!("bad file name"))?);
                        fs::copy(p, &dst)?;
                        Ok(dst)
                    })
                    .collect()
            };
            let result = (|| join_and_finalize(&copy_all(video)?, &copy_all(audio)?, out))();
            let _ = fs::remove_dir_all(&work);
            result
        }
    }
}

/// Remuxes a fragmented MP4/MOV in place into a normal file with the index up front (a stream
/// copy: no re-encoding, only I/O). The original is replaced only after the new file is verified.
pub fn finalize_fragmented(path: &Path) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_string();
    let tmp = path.with_file_name(format!(
        ".finalizing-{}.{ext}",
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("capture")
    ));
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(path)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("could not run ffmpeg")?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        bail!(
            "ffmpeg could not remux the recording: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let before = probe_duration(path).unwrap_or(0.0);
    let after = probe_duration(&tmp).unwrap_or(0.0);
    // A remux must not lose footage; keep the original when it did.
    if after <= 0.0 || (before > 0.0 && after + 0.5 < before) {
        let _ = fs::remove_file(&tmp);
        bail!("the remuxed file is shorter than the original ({after:.1}s < {before:.1}s)");
    }
    fs::rename(&tmp, path).context("could not replace the recording")?;
    Ok(())
}

/// Moves a file or folder to the desktop Trash so it can still be restored from the file manager.
pub fn trash_path(path: &Path) -> Result<()> {
    use gtk4::prelude::FileExt;
    gtk4::gio::File::for_path(path)
        .trash(gtk4::gio::Cancellable::NONE)
        .map_err(|e| anyhow!("could not move {} to the Trash: {e}", path.display()))
}

/// Stops `ffmpeg` processes of this user that still write into `dir`. The GNOME recorder runs
/// its audio capture as a child process that survives a crash of the app and keeps recording
/// until stopped, so it would otherwise run on and never finalize its file.
pub fn stop_orphaned_encoders(dir: &Path) {
    let needle = dir.to_string_lossy().into_owned();
    let uid = unsafe { libc::geteuid() };
    let Ok(procs) = fs::read_dir("/proc") else {
        return;
    };
    let mut stopped = Vec::new();
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        use std::os::unix::fs::MetadataExt;
        if entry.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let comm = fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim() != "ffmpeg" {
            continue;
        }
        let cmdline = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains(&needle) {
            // SIGINT makes ffmpeg finish and write its file's index.
            unsafe { libc::kill(pid, libc::SIGINT) };
            stopped.push(pid);
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && stopped
            .iter()
            .any(|pid| Path::new(&format!("/proc/{pid}")).exists())
    {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Writes a fragmented MP4 like the recorders do and cuts it off the way a crash would, by
    /// killing ffmpeg while it is still writing.
    fn crashed_recording(path: &Path, seconds: u64) {
        let mut child = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-flush_packets",
                "1",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(seconds));
        child.kill().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn segments_are_ordered_by_part_number_not_by_name() {
        let files: Vec<PathBuf> = [
            "gnome-area (part 10).webm",
            "gnome-area.webm",
            "gnome-area (part 2).webm",
            "gnome-audio.m4a",
            "notes.txt",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let names = |v: Vec<PathBuf>| -> Vec<String> {
            v.into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(ordered_segments(&files, "gnome-area")),
            vec![
                "gnome-area.webm",
                "gnome-area (part 2).webm",
                "gnome-area (part 10).webm"
            ]
        );
        assert_eq!(
            names(ordered_segments(&files, "gnome-audio")),
            vec!["gnome-audio.m4a"]
        );
    }

    #[test]
    fn empty_and_live_folders_are_not_offered() {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("empty");
        let live = root.path().join("live");
        let junk = root.path().join("junk");
        for d in [&empty, &live, &junk] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(live.join("capture.mp4"), b"not a video").unwrap();
        fs::write(junk.join("capture.mp4"), b"not a video").unwrap();
        let scan = scan(root.path(), Some(&live));
        assert_eq!(scan.empty_dirs, vec![empty]);
        assert!(
            scan.recoverable.is_empty(),
            "unplayable data is not offered"
        );
    }

    #[test]
    fn a_recording_cut_off_by_a_crash_is_found_and_recovered() {
        if !have_ffmpeg() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("RecordingProcessing/abc");
        fs::create_dir_all(&staging).unwrap();
        crashed_recording(&staging.join("capture.mp4"), 4);

        let found = scan(&root.path().join("RecordingProcessing"), None);
        assert_eq!(found.recoverable.len(), 1);
        let rec = &found.recoverable[0];
        assert!(rec.duration_seconds >= 2.0, "got {}", rec.duration_seconds);
        assert_eq!(rec.output_extension(), "mp4");

        let out = root.path().join("out/recovered.mp4");
        recover(rec, &out).unwrap();
        let info = snapshotty_video::MediaProbeInfo::probe(&out).unwrap();
        assert!(
            info.duration_seconds >= 2.0,
            "recovered {}s",
            info.duration_seconds
        );
        // The original is untouched, so nothing is lost if the user is not happy with the result.
        assert!(staging.join("capture.mp4").exists());
    }

    #[test]
    fn gnome_segments_with_audio_are_joined_in_order() {
        if !have_ffmpeg() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("RecordingProcessing/gnome");
        fs::create_dir_all(&staging).unwrap();
        let make = |args: &[&str], name: &str| {
            let status = Command::new("ffmpeg")
                .args(["-v", "error", "-y"])
                .args(args)
                .arg(staging.join(name))
                .status()
                .unwrap();
            assert!(status.success(), "{name}");
        };
        let video = [
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=30:duration=1.2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ];
        make(&video, "gnome-area.mp4");
        make(&video, "gnome-area (part 2).mp4");
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2.4",
                "-c:a",
                "aac",
            ],
            "gnome-audio.m4a",
        );

        let found = scan(&root.path().join("RecordingProcessing"), None);
        assert_eq!(found.recoverable.len(), 1);
        let rec = &found.recoverable[0];
        match &rec.footage {
            StrandedFootage::Segments { video, audio } => {
                assert_eq!(video.len(), 2);
                assert!(video[1].to_string_lossy().contains("part 2"));
                assert_eq!(audio.len(), 1);
            }
            other => panic!("expected segments, got {other:?}"),
        }
        let out = root.path().join("joined.mp4");
        recover(rec, &out).unwrap();
        let info = snapshotty_video::MediaProbeInfo::probe(&out).unwrap();
        assert!(info.duration_seconds >= 2.0, "{}", info.duration_seconds);
        assert!(
            staging.join("gnome-area.mp4").exists(),
            "inputs stay until saved"
        );
        assert!(!staging.join("recovery-work").exists());
    }

    #[test]
    fn a_paused_recording_that_never_finished_is_offered_as_one_recording() {
        if !have_ffmpeg() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("RecordingProcessing/paused");
        fs::create_dir_all(&staging).unwrap();
        for name in ["capture.mp4", "capture (part 2).mp4", "capture-joined.mp4"] {
            let status = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x180:rate=30:duration=1.0",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(staging.join(name))
                .status()
                .unwrap();
            assert!(status.success());
        }
        let found = scan(&root.path().join("RecordingProcessing"), None);
        assert_eq!(found.recoverable.len(), 1);
        match &found.recoverable[0].footage {
            StrandedFootage::Segments { video, .. } => {
                assert_eq!(video.len(), 2, "capture-joined.mp4 is not a segment");
            }
            other => panic!("expected segments, got {other:?}"),
        }
        assert!(found.recoverable[0].duration_seconds >= 1.8);
    }

    #[test]
    fn finalizing_makes_a_normal_file_with_the_same_length() {
        if !have_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("capture.mp4");
        crashed_recording(&file, 3);
        let before = probe_duration(&file).unwrap();
        finalize_fragmented(&file).unwrap();
        let after = probe_duration(&file).unwrap();
        assert!((after - before).abs() < 0.6, "{before} -> {after}");
        // No fragments left: the index (moov) comes before the media data (faststart).
        let bytes = fs::read(&file).unwrap();
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap();
        let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap();
        assert!(moov < mdat, "moov must precede mdat after faststart");
        assert!(!bytes.windows(4).any(|w| w == b"moof"), "fragments remain");
    }

    #[test]
    fn orphaned_encoders_writing_into_a_folder_are_stopped() {
        if !have_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("gnome-audio.m4a");
        let mut child = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
            ])
            .arg(&out)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));
        stop_orphaned_encoders(dir.path());
        // SIGINT ends ffmpeg normally, so the audio file has its index and plays.
        let status = child.wait().unwrap();
        let _ = status;
        assert!(
            snapshotty_video::MediaProbeInfo::probe(&out).is_ok(),
            "the audio file was not finalized"
        );
    }
}
