//! Peer identity for the CLI socket: `SO_PEERCRED` credentials plus a `/proc` parent walk that finds the
//! application responsible for a `snapshotty` invocation (the terminal, editor, AI agent, … that spawned it).

use std::collections::HashMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCreds {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Reads the kernel-attested credentials of the process on the other end of `stream`.
pub fn peer_credentials(stream: &UnixStream) -> std::io::Result<PeerCreds> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and `len` matches the buffer size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(PeerCreds {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
    })
}

/// Effective uid of this process.
pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

/// The application a CLI invocation is attributed to, used as the authorization key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    /// Stable key stored in `prefs.cli_approved_callers` (`app:<desktop-id>` or `exe:<path>`).
    pub key: String,
    pub display_name: String,
    pub app_id: Option<String>,
    pub path: String,
    pub pid: i32,
}

#[derive(Debug, Clone)]
struct ProcInfo {
    comm: String,
    exe: Option<PathBuf>,
    ppid: i32,
}

fn read_proc(root: &Path, pid: i32) -> Option<ProcInfo> {
    let base = root.join(pid.to_string());
    let stat = fs::read_to_string(base.join("stat")).ok()?;
    let (comm, ppid) = parse_stat(&stat)?;
    let exe = fs::read_link(base.join("exe")).ok();
    Some(ProcInfo { comm, exe, ppid })
}

/// Parses `pid (comm) S ppid …`; `comm` may itself contain spaces and parentheses.
pub fn parse_stat(stat: &str) -> Option<(String, i32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat[open + 1..close].to_string();
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    let ppid = rest.get(1)?.parse::<i32>().ok()?;
    Some((comm, ppid))
}

/// Shells and wrappers that never identify the responsible application on their own.
fn is_transparent_process(comm: &str) -> bool {
    let c = comm.trim().to_ascii_lowercase();
    matches!(
        c.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "xonsh"
            | "elvish"
            | "env"
            | "sudo"
            | "su"
            | "doas"
            | "timeout"
            | "nohup"
            | "setsid"
            | "xargs"
            | "time"
            | "snapshotty"
            | "snapshotty-app"
            | "script"
            | "watch"
    )
}

fn friendly_name_for(comm: &str) -> Option<&'static str> {
    Some(match comm.trim().to_ascii_lowercase().as_str() {
        "gnome-terminal-" | "gnome-terminal-server" => "GNOME Terminal",
        "konsole" => "Konsole",
        "ptyxis-agent" | "ptyxis" => "Ptyxis",
        "kitty" => "kitty",
        "alacritty" => "Alacritty",
        "wezterm-gui" | "wezterm" => "WezTerm",
        "tilix" => "Tilix",
        "xterm" => "XTerm",
        "foot" => "foot",
        "code" => "Visual Studio Code",
        "claude" => "Claude Code",
        "codex" => "Codex CLI",
        "gemini" => "Gemini CLI",
        "opencode" => "OpenCode",
        "gsd-media-keys" | "gsd-media-key" => "GNOME Shortcuts",
        "node" => "Node.js",
        "python3" | "python" => "Python",
        _ => return None,
    })
}

/// Resolves the responsible caller of the client process `client_pid`.
pub fn resolve_caller(client_pid: i32) -> CallerIdentity {
    resolve_caller_in(Path::new("/proc"), client_pid)
}

pub fn resolve_caller_in(proc_root: &Path, client_pid: i32) -> CallerIdentity {
    let own = read_proc(proc_root, client_pid);
    let mut chosen: Option<(i32, ProcInfo)> = None;
    let mut next = own.as_ref().map(|p| p.ppid).unwrap_or(0);
    let mut hops = 0;
    let mut last_seen: Option<(i32, ProcInfo)> = None;
    while next > 1 && hops < 16 {
        let Some(info) = read_proc(proc_root, next) else {
            break;
        };
        let pid = next;
        next = info.ppid;
        hops += 1;
        if !is_transparent_process(&info.comm) {
            chosen = Some((pid, info));
            break;
        }
        last_seen = Some((pid, info));
    }

    let (pid, info) = match chosen {
        Some(c) => c,
        None => match (last_seen, own) {
            // Only shells above us (e.g. a login shell): attribute to the outermost shell.
            (Some(c), _) => c,
            (None, Some(own_info)) => (client_pid, own_info),
            (None, None) => {
                return CallerIdentity {
                    key: format!("pid:{client_pid}"),
                    display_name: format!("Process {client_pid}"),
                    app_id: None,
                    path: String::new(),
                    pid: client_pid,
                };
            }
        },
    };

    let exe_path = info
        .exe
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let exe_base = Path::new(&exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(info.comm.as_str())
        .to_string();

    let desktop = desktop_entry_for(&exe_base).or_else(|| desktop_entry_for(&info.comm));
    let (app_id, desktop_name) = match desktop {
        Some((id, name)) => (Some(id), Some(name)),
        None => (None, None),
    };
    let display_name = desktop_name
        .or_else(|| friendly_name_for(&info.comm).map(str::to_string))
        .or_else(|| friendly_name_for(&exe_base).map(str::to_string))
        .unwrap_or_else(|| {
            if exe_base.is_empty() {
                info.comm.clone()
            } else {
                exe_base.clone()
            }
        });
    let key = match (&app_id, exe_path.is_empty()) {
        (Some(id), _) => format!("app:{id}"),
        (None, false) => format!("exe:{exe_path}"),
        (None, true) => format!("comm:{}", info.comm),
    };
    CallerIdentity {
        key,
        display_name,
        app_id,
        path: exe_path,
        pid,
    }
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
        for d in xdg.split(':').filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(d).join("applications"));
        }
    }
    for d in [
        "/usr/share/applications",
        "/usr/local/share/applications",
        "/var/lib/flatpak/exports/share/applications",
        "/var/lib/snapd/desktop/applications",
    ] {
        dirs.push(PathBuf::from(d));
    }
    dirs
}

type DesktopCache = Mutex<HashMap<String, Option<(String, String)>>>;

/// Finds the `.desktop` entry whose `Exec=` binary is `binary`, returning `(desktop id, Name)`.
fn desktop_entry_for(binary: &str) -> Option<(String, String)> {
    static CACHE: OnceLock<DesktopCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if binary.is_empty() {
        return None;
    }
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(binary)
    {
        return hit.clone();
    }
    let found = scan_desktop_entries(binary);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(binary.to_string(), found.clone());
    }
    found
}

fn scan_desktop_entries(binary: &str) -> Option<(String, String)> {
    let mut scanned = 0usize;
    for dir in desktop_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            scanned += 1;
            if scanned > 3000 {
                return None;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(name) = desktop_name_if_exec_matches(&text, binary) {
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                return Some((id, name));
            }
        }
    }
    None
}

/// Returns the `Name=` of a desktop file whose first `Exec=` token has basename `binary`.
pub fn desktop_name_if_exec_matches(text: &str, binary: &str) -> Option<String> {
    let mut in_entry = false;
    let mut name: Option<String> = None;
    let mut exec_matches = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = line.strip_prefix("Name=")
            && name.is_none()
        {
            name = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Exec=") {
            let mut tokens = v
                .split_whitespace()
                .filter(|t| *t != "env" && !t.contains('='));
            if let Some(first) = tokens.next() {
                let base = first.trim_matches('"').rsplit('/').next().unwrap_or(first);
                exec_matches = base == binary;
            }
        }
    }
    if exec_matches {
        name.filter(|n| !n.is_empty())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_parser_handles_spaces_and_parens_in_comm() {
        let (comm, ppid) = parse_stat("42 (tmux: server (x)) S 7 42 42 0 -1").unwrap();
        assert_eq!(comm, "tmux: server (x)");
        assert_eq!(ppid, 7);
        assert!(parse_stat("garbage").is_none());
    }

    #[test]
    fn desktop_exec_matching_requires_basename_match() {
        let text = "[Desktop Entry]\nName=Konsole\nExec=/usr/bin/konsole %u\n[Desktop Action x]\nName=Other\n";
        assert_eq!(
            desktop_name_if_exec_matches(text, "konsole").as_deref(),
            Some("Konsole")
        );
        assert!(desktop_name_if_exec_matches(text, "xterm").is_none());
    }

    fn fake_proc(root: &Path, pid: i32, comm: &str, ppid: i32) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("stat"),
            format!("{pid} ({comm}) S {ppid} 0 0 0 0\n"),
        )
        .unwrap();
    }

    #[test]
    fn caller_walk_skips_shells_and_cli() {
        let tmp = tempfile::tempdir().unwrap();
        fake_proc(tmp.path(), 500, "snapshotty", 400);
        fake_proc(tmp.path(), 400, "bash", 300);
        fake_proc(tmp.path(), 300, "faketerm", 1);
        let caller = resolve_caller_in(tmp.path(), 500);
        assert_eq!(caller.pid, 300);
        assert_eq!(caller.display_name, "faketerm");
        assert!(caller.key.starts_with("comm:") || caller.key.starts_with("app:"));
    }

    #[test]
    fn caller_walk_falls_back_to_outermost_shell_then_self() {
        let tmp = tempfile::tempdir().unwrap();
        fake_proc(tmp.path(), 500, "snapshotty", 400);
        fake_proc(tmp.path(), 400, "bash", 1);
        assert_eq!(resolve_caller_in(tmp.path(), 500).pid, 400);

        let tmp2 = tempfile::tempdir().unwrap();
        fake_proc(tmp2.path(), 600, "snapshotty", 1);
        assert_eq!(resolve_caller_in(tmp2.path(), 600).pid, 600);
    }
}
