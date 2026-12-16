//! Platform backend for the Snapshotty desktop app.
//!
//! * [`display_capture`]: display / window enumeration and tiered screen capture
//!   (GNOME ShellBridge D-Bus → XDG portals → `grim` → X11), AT-SPI smart-element inspection.
//! * [`recorder`]: PipeWire / GStreamer (with an FFmpeg fallback) screen recorder.
//! * [`hotkeys_clipboard`]: global shortcuts (portal + GNOME custom keybindings) and the system clipboard.

pub mod camera;
pub mod display_capture;
pub mod gnome_screencast;
pub mod hotkeys_clipboard;
pub mod recorder;
pub mod recovery;

pub use display_capture::{DisplayBackend, SmartElementHit};
pub use hotkeys_clipboard::{
    GlobalHotkeyManager, HotkeyConflict, HotkeyRegistrationReport, SystemClipboard,
};
pub use recorder::{
    ActiveRecordingSnapshot, CompletedRecording, RecordingLifecycleState, RecordingPauseTimeline,
    ScreenRecordingManager, StartRecordingRequest,
};

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Shared multi-thread tokio runtime used to drive `ashpd` portal futures from plain threads.
pub(crate) fn portal_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("snapshotty-portal")
            .enable_all()
            .build()
            .expect("failed to start the portal runtime")
    })
}

/// Returns true when `name` resolves to an executable in `PATH` (or is an absolute executable path).
pub(crate) fn command_exists(name: &str) -> bool {
    if name.contains('/') {
        return std::path::Path::new(name).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Runs `program args…`, returning trimmed stdout on success. Never blocks longer than `timeout`.
pub(crate) fn run_stdout(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let bytes = run_bytes(program, args, None, timeout)?;
    Some(String::from_utf8_lossy(&bytes).trim().to_string())
}

/// Runs a command with optional stdin payload, returning raw stdout bytes if it exits successfully
/// within `timeout`.
pub(crate) fn run_bytes(
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(payload), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let data = payload.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        buf
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let buf = reader.join().ok()?;
                return status.success().then_some(buf);
            }
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(_) => return None,
        }
    }
}

/// Decodes a `file://` URI (percent-encoded) to a filesystem path.
pub(crate) fn file_uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            let decoded = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = decoded {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(std::path::PathBuf::from(
        String::from_utf8_lossy(&out).into_owned(),
    ))
}

/// Percent-encodes a path into a `file://` URI.
pub(crate) fn path_to_file_uri(path: &std::path::Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_round_trip() {
        let p = std::path::Path::new("/tmp/My Shot #1.png");
        let uri = path_to_file_uri(p);
        assert_eq!(uri, "file:///tmp/My%20Shot%20%231.png");
        assert_eq!(file_uri_to_path(&uri).unwrap(), p);
    }
}
