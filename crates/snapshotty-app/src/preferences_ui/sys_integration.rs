//! Linux desktop integration helpers shared by Preferences and Onboarding: GNOME Shell extension
//! install/enable, autostart, URL scheme, CLI symlink, portal health probes, shortcut conflicts.

use anyhow::{Context, Result, anyhow};
use snapshotty_config::{ModifierMask, ShortcutConfig};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXTENSION_UUID: &str = "snapshotty-shell@snapshotty.app";

/// What `Ping()` answers in the bundled extension. A test keeps this in step with `extension.js`.
pub const BUNDLED_EXTENSION_VERSION: &str = "1.1.0";
/// The `version` in the bundled extension's `metadata.json`. A test keeps this in step too.
pub const BUNDLED_EXTENSION_METADATA_VERSION: u32 = 2;

/// How the GNOME Shell extension on this machine compares with the one bundled with the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionHealth {
    NotInstalled,
    /// The files in the extensions folder are older than the bundled ones: reinstall.
    FilesOutdated,
    /// The files are current but Shell still runs an older copy: log out and back in.
    RunningOutdated {
        running: String,
    },
    /// The files are current but Shell has not loaded the extension.
    NotRunning,
    Current,
}

impl ExtensionHealth {
    /// A sentence for Settings, or `None` when there is nothing to say.
    pub fn advice(&self) -> Option<&'static str> {
        match self {
            Self::FilesOutdated => Some(
                "A newer version of the extension ships with this app. Update it, then log out and back in once.",
            ),
            Self::RunningOutdated { .. } => Some(
                "The extension files are up to date but GNOME Shell still runs the old version. Log out and back in once.",
            ),
            Self::NotRunning => Some(
                "The extension is installed but GNOME Shell has not loaded it. Log out and back in, or enable it.",
            ),
            Self::NotInstalled | Self::Current => None,
        }
    }

    /// Needs the user to act (not merely "not installed", which is a choice).
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            Self::FilesOutdated | Self::RunningOutdated { .. } | Self::NotRunning
        )
    }
}

/// `a < b` for dotted numeric versions (`1.0.0` < `1.1.0`); a part that is not a number counts as 0.
fn version_less_than(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim()
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (mut pa, mut pb) = (parts(a), parts(b));
    let len = pa.len().max(pb.len());
    pa.resize(len, 0);
    pb.resize(len, 0);
    pa < pb
}

/// Compares the installed extension (files and the version Shell answers with) to the bundled one.
pub fn classify_extension(
    installed_metadata_version: Option<u32>,
    running_version: Option<&str>,
) -> ExtensionHealth {
    let Some(installed) = installed_metadata_version else {
        return ExtensionHealth::NotInstalled;
    };
    if installed < BUNDLED_EXTENSION_METADATA_VERSION {
        return ExtensionHealth::FilesOutdated;
    }
    match running_version {
        None => ExtensionHealth::NotRunning,
        Some(v) if version_less_than(v, BUNDLED_EXTENSION_VERSION) => {
            ExtensionHealth::RunningOutdated {
                running: v.to_string(),
            }
        }
        Some(_) => ExtensionHealth::Current,
    }
}

/// `version` from the installed extension's `metadata.json` (user folder, then system folder).
pub fn installed_extension_metadata_version() -> Option<u32> {
    [
        extension_user_dir(),
        Path::new("/usr/share/gnome-shell/extensions").join(EXTENSION_UUID),
    ]
    .into_iter()
    .find_map(|dir| {
        let text = fs::read_to_string(dir.join("metadata.json")).ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(json.get("version")?.as_u64().unwrap_or(0) as u32)
    })
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn xdg_data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local/share"))
}

pub fn xdg_config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn session_type() -> String {
    std::env::var("XDG_SESSION_TYPE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                "wayland".into()
            } else if std::env::var_os("DISPLAY").is_some() {
                "x11".into()
            } else {
                "unknown".into()
            }
        })
}

pub fn desktop_name() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into())
}

pub fn is_gnome() -> bool {
    desktop_name().to_ascii_uppercase().contains("GNOME")
}

pub fn binary_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ------------------------------------------------------------------ GNOME extension

pub fn extension_user_dir() -> PathBuf {
    xdg_data_home()
        .join("gnome-shell/extensions")
        .join(EXTENSION_UUID)
}

pub fn find_extension_source() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    // A development checkout; release binaries must not carry the build machine's path.
    #[cfg(debug_assertions)]
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../gnome-extension")
            .join(EXTENSION_UUID),
    );
    candidates.extend([
        PathBuf::from("/usr/share/snapshotty/gnome-extension").join(EXTENSION_UUID),
        PathBuf::from("/usr/local/share/snapshotty/gnome-extension").join(EXTENSION_UUID),
        PathBuf::from("/usr/share/gnome-shell/extensions").join(EXTENSION_UUID),
    ]);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(
            dir.join("../share/snapshotty/gnome-extension")
                .join(EXTENSION_UUID),
        );
        candidates.push(dir.join("../../gnome-extension").join(EXTENSION_UUID));
        candidates.push(dir.join("../../../gnome-extension").join(EXTENSION_UUID));
    }
    candidates
        .into_iter()
        .find(|p| p.join("metadata.json").exists() && p.join("extension.js").exists())
}

pub fn extension_installed() -> bool {
    extension_user_dir().join("metadata.json").exists()
        || Path::new("/usr/share/gnome-shell/extensions")
            .join(EXTENSION_UUID)
            .join("metadata.json")
            .exists()
}

/// `gnome-extensions info` state string (`ACTIVE`, `ENABLED`, `INACTIVE`, `ERROR`, …).
pub fn extension_state() -> Option<String> {
    let out = run_capture("gnome-extensions", &["info", EXTENSION_UUID])?;
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("State:") {
            return Some(rest.trim().to_ascii_uppercase());
        }
    }
    None
}

pub fn extension_enabled_in_settings() -> bool {
    run_capture("gnome-extensions", &["list", "--enabled"])
        .map(|s| s.lines().any(|l| l.trim() == EXTENSION_UUID))
        .unwrap_or(false)
}

pub struct ExtensionInstallOutcome {
    pub installed_to: PathBuf,
    pub enabled: bool,
    pub message: String,
}

/// Copies the bundled GNOME Shell extension into the user extension directory and enables it.
pub fn install_and_enable_extension() -> Result<ExtensionInstallOutcome> {
    let source = find_extension_source().ok_or_else(|| {
        anyhow!("The bundled GNOME Shell extension files were not found next to this build")
    })?;
    let dest = extension_user_dir();
    fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            fs::copy(&path, dest.join(entry.file_name()))
                .with_context(|| format!("copy {}", path.display()))?;
        }
    }
    let enabled = Command::new("gnome-extensions")
        .args(["enable", EXTENSION_UUID])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let active = extension_state()
        .map(|s| s.contains("ACTIVE") || s == "ENABLED")
        .unwrap_or(false);
    let message = if enabled && active {
        "GNOME Shell extension installed and enabled.".to_string()
    } else if enabled {
        if session_type().eq_ignore_ascii_case("wayland") {
            "Extension installed and marked enabled. Log out and back in once so GNOME Shell loads it (Wayland).".to_string()
        } else {
            "Extension installed and marked enabled. Restart GNOME Shell (Alt+F2, r) or log out and in to load it.".to_string()
        }
    } else {
        format!(
            "Extension files installed to {}. Log out and back in, then run: gnome-extensions enable {EXTENSION_UUID}",
            dest.display()
        )
    };
    Ok(ExtensionInstallOutcome {
        installed_to: dest,
        enabled: enabled && active,
        message,
    })
}

pub fn disable_extension() -> bool {
    Command::new("gnome-extensions")
        .args(["disable", EXTENSION_UUID])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ------------------------------------------------------------------ binaries, desktop entries

/// Best guess for the `snapshotty` CLI binary (sibling of this exe, `~/.local/bin`, PATH).
pub fn cli_binary() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("snapshotty");
        if is_executable(&sibling) {
            return Some(sibling);
        }
    }
    let local = cli_link_path();
    if is_executable(&local) {
        return fs::canonicalize(&local).ok().or(Some(local));
    }
    binary_in_path("snapshotty")
}

pub fn cli_link_path() -> PathBuf {
    home_dir().join(".local/bin/snapshotty")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliLinkStatus {
    Missing,
    Linked(PathBuf),
    OtherBinary(PathBuf),
}

pub fn cli_link_status() -> CliLinkStatus {
    let link = cli_link_path();
    if !link.exists() && fs::symlink_metadata(&link).is_err() {
        return match binary_in_path("snapshotty") {
            Some(p) => CliLinkStatus::OtherBinary(p),
            None => CliLinkStatus::Missing,
        };
    }
    let resolved = fs::canonicalize(&link).unwrap_or(link.clone());
    match cli_binary() {
        Some(expected) => {
            let expected = fs::canonicalize(&expected).unwrap_or(expected);
            if expected == resolved {
                CliLinkStatus::Linked(resolved)
            } else {
                CliLinkStatus::OtherBinary(resolved)
            }
        }
        None => CliLinkStatus::Linked(resolved),
    }
}

pub fn local_bin_on_path() -> bool {
    let local = home_dir().join(".local/bin");
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d == local))
        .unwrap_or(false)
}

/// Symlinks the `snapshotty` CLI into `~/.local/bin`.
pub fn install_cli_link() -> Result<PathBuf> {
    let target = cli_binary().ok_or_else(|| {
        anyhow!("The `snapshotty` command line binary was not found next to this app")
    })?;
    let target = fs::canonicalize(&target).unwrap_or(target);
    let link = cli_link_path();
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(&link).is_ok() {
        fs::remove_file(&link).with_context(|| format!("replace {}", link.display()))?;
    }
    std::os::unix::fs::symlink(&target, &link)?;
    Ok(link)
}

pub fn remove_cli_link() -> Result<()> {
    let link = cli_link_path();
    if fs::symlink_metadata(&link).is_ok() {
        fs::remove_file(&link)?;
    }
    Ok(())
}

fn exec_command_for(binary: &Path) -> String {
    let s = binary.to_string_lossy();
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.into_owned()
    }
}

fn exec_binary() -> PathBuf {
    cli_binary().unwrap_or_else(|| PathBuf::from("snapshotty"))
}

pub fn autostart_path() -> PathBuf {
    xdg_config_home().join("autostart/snapshotty-autostart.desktop")
}

pub fn autostart_enabled() -> bool {
    autostart_path().exists()
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_path();
    if !enabled {
        if path.exists() {
            fs::remove_file(&path)?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let exec = exec_command_for(&exec_binary());
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Snapshotty Background Service\nComment=Starts Snapshotty tray, global shortcuts, CLI socket, and event automations\nExec={exec} daemon\nIcon=snapshotty\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    );
    fs::write(&path, content)?;
    Ok(())
}

pub fn desktop_entry_path() -> PathBuf {
    xdg_data_home().join("applications/snapshotty.desktop")
}

/// Ensures `snapshotty.desktop` exists in the user applications dir (needed for the URL scheme).
pub fn ensure_desktop_entry() -> Result<PathBuf> {
    let path = desktop_entry_path();
    if path.exists() {
        return Ok(path);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let exec = exec_command_for(&exec_binary());
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Snapshotty\nGenericName=Screenshot & Screen Recording Suite\nComment=Native screenshots, screen recording, annotation, video editing, and automations\nExec={exec} open %u\nIcon=snapshotty\nTerminal=false\nCategories=Graphics;Utility;AudioVideo;Photography;\nStartupNotify=true\nStartupWMClass=app.snapshotty.Snapshotty\nMimeType=x-scheme-handler/snapshotty;application/x-snapshotty-automation;\n"
    );
    fs::write(&path, content)?;
    let _ = Command::new("update-desktop-database")
        .arg(path.parent().unwrap_or(Path::new(".")))
        .output();
    Ok(path)
}

pub fn url_scheme_registered() -> bool {
    run_capture(
        "xdg-mime",
        &["query", "default", "x-scheme-handler/snapshotty"],
    )
    .map(|s| s.trim() == "snapshotty.desktop")
    .unwrap_or(false)
}

pub fn set_url_scheme_handler(enabled: bool) -> Result<()> {
    if enabled {
        ensure_desktop_entry()?;
        let status = Command::new("xdg-mime")
            .args([
                "default",
                "snapshotty.desktop",
                "x-scheme-handler/snapshotty",
            ])
            .status()
            .context("run xdg-mime")?;
        if !status.success() {
            return Err(anyhow!(
                "xdg-mime could not register the snapshotty:// handler"
            ));
        }
    } else {
        // Remove only our own association from the user's mimeapps.list.
        let list = xdg_config_home().join("mimeapps.list");
        if let Ok(content) = fs::read_to_string(&list) {
            let filtered: Vec<&str> = content
                .lines()
                .filter(|l| !l.starts_with("x-scheme-handler/snapshotty="))
                .collect();
            fs::write(&list, filtered.join("\n") + "\n")?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ health probes

pub fn gst_element_available(name: &str) -> bool {
    if gstreamer::init().is_err() {
        return false;
    }
    gstreamer::ElementFactory::find(name).is_some()
}

pub fn camera_devices() -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir("/dev")
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.starts_with("video").then(|| format!("/dev/{name}"))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Reads `version` of a desktop portal interface (e.g. `org.freedesktop.portal.ScreenCast`).
pub fn portal_interface_version(interface: &str) -> Option<u32> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        interface.to_string(),
    )
    .ok()?;
    proxy.get_property::<u32>("version").ok()
}

pub fn dbus_name_has_owner(name: &str) -> bool {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    let Ok(reply) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    ) else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

pub fn status_notifier_host_present() -> bool {
    dbus_name_has_owner("org.kde.StatusNotifierWatcher")
}

pub fn secret_service_present() -> bool {
    dbus_name_has_owner("org.freedesktop.secrets")
}

// ------------------------------------------------------------------ shortcut conflicts

/// Parses a GNOME accelerator string such as `<Super><Shift>s` into a `ShortcutConfig`.
pub fn parse_gnome_accelerator(raw: &str) -> Option<ShortcutConfig> {
    let mut mods = ModifierMask::NONE;
    let mut rest = raw.trim();
    while let Some(stripped) = rest.strip_prefix('<') {
        let end = stripped.find('>')?;
        let name = stripped[..end].to_ascii_lowercase();
        match name.as_str() {
            "super" | "mod4" | "meta" => mods |= ModifierMask::SUPER,
            "primary" | "control" | "ctrl" => mods |= ModifierMask::CONTROL,
            "alt" | "mod1" => mods |= ModifierMask::ALT,
            "shift" => mods |= ModifierMask::SHIFT,
            _ => {}
        }
        rest = &stripped[end + 1..];
    }
    let key = match rest.to_ascii_lowercase().as_str() {
        "print" => "Print".to_string(),
        "minus" => "-".to_string(),
        "equal" => "=".to_string(),
        "comma" => ",".to_string(),
        "period" => ".".to_string(),
        "slash" => "/".to_string(),
        "backslash" => "\\".to_string(),
        "space" => "Space".to_string(),
        "return" => "Return".to_string(),
        "escape" => "Escape".to_string(),
        "tab" => "Tab".to_string(),
        "backspace" => "Backspace".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "" => return None,
        other => other.to_ascii_uppercase(),
    };
    Some(ShortcutConfig::new(key, mods))
}

/// Collects GNOME system shortcuts (`org.gnome.shell.keybindings`, `org.gnome.desktop.wm.keybindings`,
/// `org.gnome.settings-daemon.plugins.media-keys`) as `(label, ShortcutConfig)`.
pub fn system_shortcuts() -> Vec<(String, ShortcutConfig)> {
    let mut out = Vec::new();
    for schema in [
        "org.gnome.shell.keybindings",
        "org.gnome.desktop.wm.keybindings",
        "org.gnome.settings-daemon.plugins.media-keys",
    ] {
        let Some(text) = run_capture("gsettings", &["list-recursively", schema]) else {
            continue;
        };
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(_schema), Some(name), Some(value)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            for accel in value.split('\'').skip(1).step_by(2) {
                if let Some(cfg) = parse_gnome_accelerator(accel)
                    && !cfg.modifiers.is_empty()
                {
                    out.push((format!("{name} ({schema})"), cfg));
                }
            }
        }
    }
    out
}

pub fn system_conflicts_for(
    config: &ShortcutConfig,
    cache: &[(String, ShortcutConfig)],
) -> Vec<String> {
    cache
        .iter()
        .filter(|(_, c)| c.matches(&config.key, config.modifiers))
        .map(|(label, _)| label.clone())
        .collect()
}

/// Opens a file/dir in the default file manager.
pub fn open_path(path: &Path) {
    let _ = Command::new("xdg-open").arg(path).spawn();
}

#[cfg(test)]
mod extension_version_tests {
    use super::*;

    fn bundled(file: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../gnome-extension")
            .join(EXTENSION_UUID)
            .join(file);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn constants_match_the_bundled_extension() {
        let metadata: serde_json::Value = serde_json::from_str(&bundled("metadata.json")).unwrap();
        assert_eq!(
            metadata["version"].as_u64(),
            Some(u64::from(BUNDLED_EXTENSION_METADATA_VERSION)),
            "metadata.json version changed: update BUNDLED_EXTENSION_METADATA_VERSION"
        );
        assert!(
            bundled("extension.js").contains(&format!("return '{BUNDLED_EXTENSION_VERSION}';")),
            "Ping() changed: update BUNDLED_EXTENSION_VERSION"
        );
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(version_less_than("1.0.0", "1.1.0"));
        assert!(version_less_than("1.9", "1.10"));
        assert!(version_less_than("1.1", "1.1.1"));
        assert!(!version_less_than("1.1.0", "1.1"));
        assert!(!version_less_than("2.0.0", "1.9.9"));
    }

    #[test]
    fn health_distinguishes_missing_old_and_not_loaded() {
        use ExtensionHealth::*;
        assert_eq!(classify_extension(None, None), NotInstalled);
        assert_eq!(classify_extension(Some(1), Some("1.0.0")), FilesOutdated);
        assert_eq!(
            classify_extension(Some(BUNDLED_EXTENSION_METADATA_VERSION), None),
            NotRunning
        );
        assert_eq!(
            classify_extension(Some(BUNDLED_EXTENSION_METADATA_VERSION), Some("1.0.0")),
            RunningOutdated {
                running: "1.0.0".into()
            }
        );
        assert_eq!(
            classify_extension(
                Some(BUNDLED_EXTENSION_METADATA_VERSION),
                Some(BUNDLED_EXTENSION_VERSION)
            ),
            Current
        );
        assert!(FilesOutdated.needs_attention());
        assert!(!NotInstalled.needs_attention());
    }
}
