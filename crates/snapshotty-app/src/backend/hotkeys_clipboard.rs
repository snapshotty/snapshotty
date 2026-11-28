//! Global hotkeys (XDG GlobalShortcuts portal + GNOME custom keybindings) and the system clipboard.

use crate::backend::{command_exists, path_to_file_uri, portal_runtime, run_bytes, run_stdout};
use crate::state::{AppAction, AppContext, RecordingStartMode};
use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use image::RgbaImage;
use snapshotty_config::{
    ClipboardImageContentOption, GlobalShortcutKind, ModifierMask, ShortcutConfig,
};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::export::futures_core::Stream;

const MEDIA_KEYS_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const CUSTOM_BINDING_SCHEMA: &str =
    "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const CUSTOM_BINDING_PREFIX: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/snapshotty-";
const SYSTEM_SCHEMAS: [&str; 3] = [
    "org.gnome.shell.keybindings",
    "org.gnome.desktop.wm.keybindings",
    "org.gnome.mutter.keybindings",
];

// ---------------------------------------------------------------------------------------------
// Accelerator helpers
// ---------------------------------------------------------------------------------------------

fn xkb_key_name(key: &str) -> String {
    match key {
        "Space" => "space".into(),
        "Backspace" => "BackSpace".into(),
        ";" => "semicolon".into(),
        "'" => "apostrophe".into(),
        "," => "comma".into(),
        "." => "period".into(),
        "/" => "slash".into(),
        "\\" => "backslash".into(),
        "[" => "bracketleft".into(),
        "]" => "bracketright".into(),
        "-" => "minus".into(),
        "=" => "equal".into(),
        "`" => "grave".into(),
        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphabetic()) => k.to_ascii_lowercase(),
        other => other.to_string(),
    }
}

/// GTK / GNOME accelerator string (`<Shift><Super>4`).
pub fn gtk_accelerator(config: &ShortcutConfig) -> String {
    let mut out = String::new();
    if config.modifiers.contains(ModifierMask::CONTROL) {
        out.push_str("<Control>");
    }
    if config.modifiers.contains(ModifierMask::ALT) {
        out.push_str("<Alt>");
    }
    if config.modifiers.contains(ModifierMask::SHIFT) {
        out.push_str("<Shift>");
    }
    if config.modifiers.contains(ModifierMask::SUPER) {
        out.push_str("<Super>");
    }
    out.push_str(&xkb_key_name(&config.key));
    out
}

/// XDG shortcuts-spec trigger (`LOGO+SHIFT+4`) used by the GlobalShortcuts portal.
pub fn portal_trigger(config: &ShortcutConfig) -> String {
    let mut parts: Vec<String> = Vec::new();
    if config.modifiers.contains(ModifierMask::CONTROL) {
        parts.push("CTRL".into());
    }
    if config.modifiers.contains(ModifierMask::ALT) {
        parts.push("ALT".into());
    }
    if config.modifiers.contains(ModifierMask::SHIFT) {
        parts.push("SHIFT".into());
    }
    if config.modifiers.contains(ModifierMask::SUPER) {
        parts.push("LOGO".into());
    }
    parts.push(xkb_key_name(&config.key));
    parts.join("+")
}

/// Canonical comparison form of an accelerator: sorted lowercase modifiers + lowercase key.
fn canonical_from_gtk(accel: &str) -> Option<String> {
    let mut mods: Vec<&'static str> = Vec::new();
    let mut rest = accel.trim();
    while let Some(stripped) = rest.strip_prefix('<') {
        let end = stripped.find('>')?;
        let name = stripped[..end].to_ascii_lowercase();
        let canon = match name.as_str() {
            "super" | "mod4" | "meta" | "hyper" => "super",
            "primary" | "control" | "ctrl" | "ctl" => "control",
            "alt" | "mod1" => "alt",
            "shift" => "shift",
            _ => return None,
        };
        if !mods.contains(&canon) {
            mods.push(canon);
        }
        rest = &stripped[end + 1..];
    }
    let key = rest.trim().to_ascii_lowercase();
    if key.is_empty() || key == "disabled" {
        return None;
    }
    mods.sort_unstable();
    let mut out = mods.join("+");
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(&key);
    Some(out)
}

fn canonical_for_config(config: &ShortcutConfig) -> Option<String> {
    canonical_from_gtk(&gtk_accelerator(config))
}

/// Extracts all single-quoted GVariant text strings from a `gsettings` value.
fn parse_gsettings_strings(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            let mut cur = String::new();
            while let Some(n) = chars.next() {
                match n {
                    '\\' => {
                        if let Some(esc) = chars.next() {
                            cur.push(esc);
                        }
                    }
                    '\'' => break,
                    other => cur.push(other),
                }
            }
            out.push(cur);
        }
    }
    out
}

fn gvariant_quote(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        if c == '\'' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

fn gsettings(args: &[&str]) -> Option<String> {
    run_stdout("gsettings", args, Duration::from_secs(4))
}

fn schema_exists(schema: &str) -> bool {
    gsettings(&["list-schemas"])
        .map(|s| s.lines().any(|l| l.trim() == schema))
        .unwrap_or(false)
}

/// Returns `(canonical accelerator, owner description)` for all GNOME system and third-party
/// custom keybindings (excluding Snapshotty's own).
pub fn system_keybindings() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if !command_exists("gsettings") {
        return out;
    }
    let mut schemas: Vec<&str> = SYSTEM_SCHEMAS.to_vec();
    schemas.push(MEDIA_KEYS_SCHEMA);
    for schema in schemas {
        let Some(listing) = gsettings(&["list-recursively", schema]) else {
            continue;
        };
        for line in listing.lines() {
            let mut it = line.splitn(3, ' ');
            let (Some(_), Some(key), Some(value)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            if key == "custom-keybindings" {
                continue;
            }
            for accel in parse_gsettings_strings(value) {
                if let Some(canon) = canonical_from_gtk(&accel) {
                    out.push((canon, format!("{schema} · {key}")));
                }
            }
        }
    }
    for path in custom_binding_paths() {
        if path.contains("/snapshotty-") {
            continue;
        }
        let schema_path = format!("{CUSTOM_BINDING_SCHEMA}:{path}");
        let binding = gsettings(&["get", &schema_path, "binding"]).unwrap_or_default();
        let name = gsettings(&["get", &schema_path, "name"])
            .and_then(|n| parse_gsettings_strings(&n).into_iter().next())
            .unwrap_or_else(|| "custom shortcut".into());
        for accel in parse_gsettings_strings(&binding) {
            if let Some(canon) = canonical_from_gtk(&accel) {
                out.push((canon, format!("Custom shortcut “{name}”")));
            }
        }
    }
    out
}

/// Returns the owner of a conflicting system binding for `config`, if any.
pub fn system_conflict_for(config: &ShortcutConfig) -> Option<String> {
    let canon = canonical_for_config(config)?;
    system_keybindings()
        .into_iter()
        .find(|(c, _)| *c == canon)
        .map(|(_, owner)| owner)
}

fn custom_binding_paths() -> Vec<String> {
    gsettings(&["get", MEDIA_KEYS_SCHEMA, "custom-keybindings"])
        .map(|v| parse_gsettings_strings(&v))
        .unwrap_or_default()
}

fn is_gnome_session() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    desktop.contains("gnome") || desktop.contains("unity") || desktop.contains("budgie")
}

/// Resolves the `snapshotty` CLI invocation embedded into GNOME keybindings.
fn cli_command() -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join("snapshotty"));
        }
    }
    if let Some(home) = dirs_home() {
        candidates.push(home.join(".local/bin/snapshotty"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("snapshotty"));
    }
    let found = candidates.into_iter().find(|p| p.is_file());
    match found {
        Some(p) => {
            let s = p.to_string_lossy().into_owned();
            if s.contains(' ') {
                format!("\"{s}\"")
            } else {
                s
            }
        }
        None => "snapshotty".to_string(),
    }
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

// ---------------------------------------------------------------------------------------------
// Registration report
// ---------------------------------------------------------------------------------------------

/// A shortcut that collides with a system / third-party keybinding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflict {
    pub slug: String,
    pub title: String,
    pub accelerator: String,
    pub conflicts_with: String,
}

/// Outcome of [`GlobalHotkeyManager::sync_shortcuts`].
#[derive(Debug, Clone, Default)]
pub struct HotkeyRegistrationReport {
    /// `portal`, `gnome-settings` or `none`.
    pub backend: String,
    /// `(slug, human readable accelerator)` for every shortcut handed to the backend.
    pub registered: Vec<(String, String)>,
    pub conflicts: Vec<HotkeyConflict>,
    /// `(slug, reason)` for shortcuts that could not be registered.
    pub failures: Vec<(String, String)>,
    /// Free-form note (for example “waiting for portal approval”).
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
struct ShortcutEntry {
    slug: String,
    title: String,
    config: ShortcutConfig,
}

enum PortalCmd {
    Bind(
        Vec<ShortcutEntry>,
        Box<dyn FnOnce(std::result::Result<usize, String>) + Send>,
    ),
    Release,
}

/// Registers the user's global shortcuts and routes activations to [`AppAction`]s.
pub struct GlobalHotkeyManager {
    ctx: Arc<AppContext>,
    weak_self: Weak<GlobalHotkeyManager>,
    portal_tx: Mutex<Option<UnboundedSender<PortalCmd>>>,
    portal_bound: AtomicBool,
    started: AtomicBool,
    last_report: Mutex<HotkeyRegistrationReport>,
    last_signature: Mutex<String>,
}

impl GlobalHotkeyManager {
    pub fn new(ctx: Arc<AppContext>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            ctx,
            weak_self: weak.clone(),
            portal_tx: Mutex::new(None),
            portal_bound: AtomicBool::new(false),
            started: AtomicBool::new(false),
            last_report: Mutex::new(HotkeyRegistrationReport {
                backend: "none".into(),
                ..Default::default()
            }),
            last_signature: Mutex::new(String::new()),
        })
    }

    /// Starts the portal listener, performs the first sync and watches preferences for changes.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, rx) = unbounded_channel::<PortalCmd>();
        if let Ok(mut slot) = self.portal_tx.lock() {
            *slot = Some(tx);
        }
        let ctx = self.ctx.clone();
        portal_runtime().spawn(async move {
            portal_loop(ctx, rx).await;
        });

        let me = self.clone();
        std::thread::Builder::new()
            .name("snapshotty-hotkey-sync".into())
            .spawn(move || {
                me.sync_shortcuts();
                loop {
                    std::thread::sleep(Duration::from_secs(3));
                    if Arc::strong_count(&me) <= 1 {
                        break;
                    }
                    let sig = me.preferences_signature();
                    let changed = me.last_signature.lock().map(|s| *s != sig).unwrap_or(false);
                    if changed {
                        me.sync_shortcuts();
                    }
                }
            })
            .ok();
    }

    /// Latest registration report.
    pub fn last_report(&self) -> HotkeyRegistrationReport {
        self.last_report
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default()
    }

    fn preferences_signature(&self) -> String {
        let prefs = self.ctx.prefs();
        let mut sig = serde_json::to_string(&prefs.shortcuts.global_bindings).unwrap_or_default();
        sig.push_str(&format!(
            "|{}|{:?}",
            prefs.shortcuts.enabled, prefs.shortcuts.disabled_global_shortcuts
        ));
        if let Ok(store) = self.ctx.automations.read() {
            for a in store.automations() {
                if a.enabled
                    && let Some(h) = a.hotkey()
                {
                    sig.push_str(&format!("|{}={}", a.id, h.format_display()));
                }
            }
        }
        sig
    }

    fn collect_entries(&self) -> Vec<ShortcutEntry> {
        let prefs = self.ctx.prefs();
        let mut entries = Vec::new();
        if !prefs.shortcuts.enabled {
            return entries;
        }
        for kind in GlobalShortcutKind::ALL {
            if !prefs.shortcuts.is_global_enabled(kind) {
                continue;
            }
            let Some(cfg) = prefs.shortcuts.global_shortcut(kind) else {
                continue;
            };
            entries.push(ShortcutEntry {
                slug: Self::slug_for_kind(kind),
                title: kind.display_name().to_string(),
                config: cfg.clone(),
            });
        }
        if let Ok(store) = self.ctx.automations.read() {
            for a in store.automations() {
                if !a.enabled {
                    continue;
                }
                if let Some(h) = a.hotkey() {
                    entries.push(ShortcutEntry {
                        slug: format!("automation:{}", a.id),
                        title: format!("Automation: {}", a.name),
                        config: h.clone(),
                    });
                }
            }
        }
        entries
    }

    /// Slug (`area-annotate`, `capture-toolbar`, …) used by `snapshotty trigger <slug>` for `kind`.
    pub fn slug_for_kind(kind: GlobalShortcutKind) -> String {
        kind.config_key().replace('_', "-")
    }

    /// Re-reads preferences and (re)registers every enabled global shortcut.
    pub fn sync_shortcuts(&self) -> HotkeyRegistrationReport {
        let entries = self.collect_entries();
        if let Ok(mut sig) = self.last_signature.lock() {
            *sig = self.preferences_signature();
        }
        let mut report = HotkeyRegistrationReport {
            backend: "none".into(),
            ..Default::default()
        };

        // Conflict detection against GNOME shell / WM / media-key bindings.
        let system = system_keybindings();
        let mut seen: Vec<(String, String)> = Vec::new();
        for e in &entries {
            let Some(canon) = canonical_for_config(&e.config) else {
                report.failures.push((
                    e.slug.clone(),
                    format!("Unsupported key “{}”", e.config.key),
                ));
                continue;
            };
            if let Some((_, owner)) = system.iter().find(|(c, _)| *c == canon) {
                report.conflicts.push(HotkeyConflict {
                    slug: e.slug.clone(),
                    title: e.title.clone(),
                    accelerator: e.config.format_display(),
                    conflicts_with: owner.clone(),
                });
            }
            if let Some((_, other)) = seen.iter().find(|(c, _)| *c == canon) {
                report.conflicts.push(HotkeyConflict {
                    slug: e.slug.clone(),
                    title: e.title.clone(),
                    accelerator: e.config.format_display(),
                    conflicts_with: format!("Snapshotty · {other}"),
                });
            }
            seen.push((canon, e.title.clone()));
        }
        let usable: Vec<ShortcutEntry> = entries
            .into_iter()
            .filter(|e| canonical_for_config(&e.config).is_some())
            .collect();

        if usable.is_empty() {
            self.release_portal();
            self.portal_bound.store(false, Ordering::SeqCst);
            if let Err(err) = apply_gnome_bindings(&[]) {
                report.note = Some(format!("Could not clear GNOME keybindings: {err}"));
            }
            self.store_report(&report);
            return report;
        }

        let portal_possible = self.started.load(Ordering::SeqCst)
            && self.portal_tx.lock().map(|t| t.is_some()).unwrap_or(false)
            && portal_global_shortcuts_available();

        if portal_possible {
            report.backend = "portal".into();
            report.registered = usable
                .iter()
                .map(|e| (e.slug.clone(), e.config.format_display()))
                .collect();
            report.note = Some(
                "Bound through the GlobalShortcuts portal (approve the desktop prompt if shown)."
                    .into(),
            );
            let weak = self.weak_self.clone();
            let fallback_entries = usable.clone();
            let cmd = PortalCmd::Bind(
                usable.clone(),
                Box::new(move |result| {
                    let Some(me) = weak.upgrade() else { return };
                    match result {
                        Ok(_) => {
                            me.portal_bound.store(true, Ordering::SeqCst);
                            // Avoid double activation: drop GNOME keybindings once the portal owns them.
                            let _ = apply_gnome_bindings(&[]);
                        }
                        Err(reason) => {
                            me.portal_bound.store(false, Ordering::SeqCst);
                            me.ctx.logger.log(
                                snapshotty_core::DiagnosticLogLevel::Wrn,
                                snapshotty_core::DiagnosticLogCategory::System,
                                &format!("GlobalShortcuts portal bind failed: {reason}"),
                                None,
                            );
                            let mut fallback = HotkeyRegistrationReport {
                                backend: "none".into(),
                                ..Default::default()
                            };
                            if is_gnome_session() {
                                match apply_gnome_bindings(&fallback_entries) {
                                    Ok(()) => {
                                        fallback.backend = "gnome-settings".into();
                                        fallback.registered = fallback_entries
                                            .iter()
                                            .map(|e| (e.slug.clone(), e.config.format_display()))
                                            .collect();
                                    }
                                    Err(err) => {
                                        fallback.failures.push(("*".into(), err.to_string()))
                                    }
                                }
                            } else {
                                fallback.failures.push(("*".into(), reason));
                            }
                            me.store_report(&fallback);
                        }
                    }
                }),
            );
            let sent = self
                .portal_tx
                .lock()
                .ok()
                .and_then(|t| t.as_ref().map(|tx| tx.send(cmd).is_ok()))
                .unwrap_or(false);
            if sent {
                self.store_report(&report);
                return report;
            }
            report = HotkeyRegistrationReport {
                backend: "none".into(),
                conflicts: report.conflicts,
                ..Default::default()
            };
        }

        self.release_portal();
        if is_gnome_session() && command_exists("gsettings") && schema_exists(MEDIA_KEYS_SCHEMA) {
            match apply_gnome_bindings(&usable) {
                Ok(()) => {
                    report.backend = "gnome-settings".into();
                    report.registered = usable
                        .iter()
                        .map(|e| (e.slug.clone(), e.config.format_display()))
                        .collect();
                }
                Err(err) => {
                    for e in &usable {
                        report.failures.push((e.slug.clone(), err.to_string()));
                    }
                }
            }
        } else {
            for e in &usable {
                report.failures.push((
                    e.slug.clone(),
                    "No global shortcut backend is available on this desktop".into(),
                ));
            }
        }
        self.store_report(&report);
        report
    }

    fn store_report(&self, report: &HotkeyRegistrationReport) {
        if let Ok(mut slot) = self.last_report.lock() {
            *slot = report.clone();
        }
    }

    fn release_portal(&self) {
        if self.portal_bound.swap(false, Ordering::SeqCst)
            && let Ok(tx) = self.portal_tx.lock()
            && let Some(tx) = tx.as_ref()
        {
            let _ = tx.send(PortalCmd::Release);
        }
    }

    /// Routes a `snapshotty trigger <slug>` / hotkey activation to the UI. Returns `true` when the
    /// slug is recognised (recording-only slugs received while idle are recognised but ignored).
    pub fn dispatch_trigger_slug(ctx: &AppContext, slug: &str) -> bool {
        Self::dispatch_trigger_slug_with_files(ctx, slug, Vec::new())
    }

    /// Dispatches a trigger slug, forwarding optional file paths to file-aware actions such as
    /// `file-picker` or `automation:<ref>`.
    pub fn dispatch_trigger_slug_with_files(
        ctx: &AppContext,
        slug: &str,
        files: Vec<PathBuf>,
    ) -> bool {
        let is_recording = ctx.is_recording.load(Ordering::SeqCst);
        match resolve_slug(slug, is_recording) {
            SlugResolution::Unknown => false,
            SlugResolution::Ignored => true,
            SlugResolution::Action(mut action) => {
                if !files.is_empty() {
                    match &mut action {
                        AppAction::ShowFileAutomationPicker { files: target }
                        | AppAction::RunAutomation { files: target, .. }
                        | AppAction::OpenCombine { files: target } => {
                            *target = files;
                        }
                        AppAction::OpenAnnotate { path, .. }
                        | AppAction::OpenVideoEditor { path, .. }
                            if path.is_none() =>
                        {
                            *path = files.into_iter().next();
                        }
                        _ => {}
                    }
                }
                ctx.dispatch(action);
                true
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Slug → action mapping
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
enum SlugResolution {
    Unknown,
    Ignored,
    Action(AppAction),
}

fn capture_area(window: bool, annotate: bool, delayed: bool, toolbar: bool) -> AppAction {
    AppAction::CaptureArea {
        initial_window_mode: window,
        inline_annotate: annotate,
        delayed,
        via_toolbar: toolbar,
    }
}

fn resolve_slug(raw: &str, is_recording: bool) -> SlugResolution {
    use SlugResolution::{Action, Ignored, Unknown};
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("snapshotty://")
        .unwrap_or(trimmed)
        .trim_start_matches("trigger/");

    for prefix in ["automation:", "automation/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let reference = rest.trim();
            if reference.is_empty() {
                return Unknown;
            }
            return Action(AppAction::RunAutomation {
                ref_str: reference.to_string(),
                files: Vec::new(),
                external: false,
            });
        }
    }
    for prefix in ["preferences:", "settings:"] {
        if let Some(tab) = trimmed.to_ascii_lowercase().strip_prefix(prefix) {
            let tab = tab.trim();
            return Action(AppAction::OpenPreferences {
                tab: (!tab.is_empty()).then(|| tab.to_string()),
            });
        }
    }

    let slug: String = trimmed
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' || c == ' ' { '-' } else { c })
        .collect();

    let recording_only = |action: AppAction| {
        if is_recording {
            Action(action)
        } else {
            Ignored
        }
    };

    match slug.as_str() {
        "capture-area" | "area" | "capture-area-select" => {
            Action(capture_area(false, false, false, false))
        }
        "capture-area-annotate" | "area-annotate" | "annotate-area" => {
            Action(capture_area(false, true, false, false))
        }
        "capture-window" | "window" => Action(capture_area(true, false, false, false)),
        "capture-active-window" | "active-window" => Action(AppAction::CaptureActiveWindow),
        "capture-fullscreen" | "fullscreen" | "capture-screen" | "screen" => {
            Action(AppAction::CaptureFullscreen { delayed: false })
        }
        "delayed-fullscreen" | "capture-delayed-fullscreen" => {
            Action(AppAction::CaptureFullscreen { delayed: true })
        }
        "delayed-capture" | "capture-delayed" | "delayed" => {
            Action(capture_area(false, false, true, false))
        }
        "repeat-area" | "capture-repeat" | "repeat" | "capture-repeat-area" => {
            Action(AppAction::CaptureRepeatArea)
        }
        "scrolling-capture" | "capture-scrolling" | "scrolling" | "scroll" => {
            Action(AppAction::CaptureScrolling)
        }
        "ocr" | "capture-ocr" | "capture-text" | "text" => {
            Action(AppAction::CaptureOcr { translate: false })
        }
        "translate" | "capture-translate" | "snip-to-translate" => {
            Action(AppAction::CaptureOcr { translate: true })
        }
        "smart-element" | "capture-smart-element" => Action(AppAction::CaptureSmartElement),
        "object-cutout" | "capture-object-cutout" | "capture-cutout" | "cutout" => {
            Action(AppAction::CaptureObjectCutout)
        }
        "pick-color" | "color-picker" | "capture-color" => Action(AppAction::PickColor),
        "measure-screen" | "measure" | "ruler" | "screen-ruler" => Action(AppAction::MeasureScreen),
        "capture-toolbar" | "unified-capture" | "toolbar" => {
            Action(capture_area(false, false, false, true))
        }
        "recording" | "record" | "start-recording" | "capture-recording" | "record-area" => {
            if is_recording {
                Action(AppAction::StopRecording)
            } else {
                Action(AppAction::StartRecording {
                    mode: RecordingStartMode::Area,
                })
            }
        }
        "record-screen" => {
            if is_recording {
                Action(AppAction::StopRecording)
            } else {
                Action(AppAction::StartRecording {
                    mode: RecordingStartMode::Screen,
                })
            }
        }
        "record-window" => {
            if is_recording {
                Action(AppAction::StopRecording)
            } else {
                Action(AppAction::StartRecording {
                    mode: RecordingStartMode::Window,
                })
            }
        }
        "stop-recording" | "recording-stop" => recording_only(AppAction::StopRecording),
        "toggle-recording" => Action(AppAction::ToggleRecordingShortcut),
        "pause-resume-recording"
        | "pause-recording"
        | "resume-recording"
        | "toggle-pause"
        | "pause-resume" => recording_only(AppAction::PauseResumeRecording),
        "toggle-pen-recording" | "toggle-pen" | "recording-pen" => {
            recording_only(AppAction::ToggleRecordingPen)
        }
        "restart-recording" => recording_only(AppAction::RestartRecording),
        "delete-recording" | "cancel-recording" | "cancel-delete-recording" => {
            recording_only(AppAction::CancelDeleteRecording)
        }
        "annotate" | "open-annotate" => Action(AppAction::OpenAnnotate {
            path: None,
            quick_access_id: None,
        }),
        "video-editor" | "open-video-editor" => Action(AppAction::OpenVideoEditor {
            path: None,
            quick_access_id: None,
        }),
        "cloud-uploads" | "open-cloud-uploads" | "cloud" => Action(AppAction::OpenCloudUploads),
        "history" | "toggle-history" | "open-history" => Action(AppAction::ToggleHistory),
        "shortcut-list"
        | "shortcuts"
        | "keyboard-shortcuts"
        | "shortcut-overlay"
        | "toggle-shortcut-overlay" => Action(AppAction::ToggleShortcutOverlay),
        "preferences" | "settings" | "open-preferences" => {
            Action(AppAction::OpenPreferences { tab: None })
        }
        "onboarding" | "open-onboarding" => Action(AppAction::OpenOnboarding { force: true }),
        "whats-new" | "open-whats-new" => Action(AppAction::OpenWhatsNew),
        "file-picker" | "automation-picker" => {
            Action(AppAction::ShowFileAutomationPicker { files: Vec::new() })
        }
        "quit" => Action(AppAction::Quit),
        _ => Unknown,
    }
}

// ---------------------------------------------------------------------------------------------
// GNOME custom keybinding backend
// ---------------------------------------------------------------------------------------------

fn apply_gnome_bindings(entries: &[ShortcutEntry]) -> Result<()> {
    if !command_exists("gsettings") {
        bail!("gsettings is not installed");
    }
    if !schema_exists(MEDIA_KEYS_SCHEMA) {
        bail!("GNOME media-keys schema not found");
    }
    let current = custom_binding_paths();
    let others: Vec<String> = current
        .iter()
        .filter(|p| !p.starts_with(CUSTOM_BINDING_PREFIX))
        .cloned()
        .collect();
    let existing_ours: Vec<String> = current
        .iter()
        .filter(|p| p.starts_with(CUSTOM_BINDING_PREFIX))
        .cloned()
        .collect();

    let command_base = cli_command();
    let mut new_paths: Vec<String> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let path = format!("{CUSTOM_BINDING_PREFIX}{idx}/");
        let schema_path = format!("{CUSTOM_BINDING_SCHEMA}:{path}");
        let accel = gtk_accelerator(&entry.config);
        let command = format!("{command_base} trigger {}", entry.slug);
        let name = format!("Snapshotty: {}", entry.title);
        for (key, value) in [
            ("name", gvariant_quote(&name)),
            ("command", gvariant_quote(&command)),
            ("binding", gvariant_quote(&accel)),
        ] {
            if gsettings(&["set", &schema_path, key, &value]).is_none() {
                bail!("gsettings refused to set {key} for {}", entry.slug);
            }
        }
        new_paths.push(path);
    }

    for stale in existing_ours.iter().filter(|p| !new_paths.contains(p)) {
        let schema_path = format!("{CUSTOM_BINDING_SCHEMA}:{stale}");
        for key in ["name", "command", "binding"] {
            let _ = gsettings(&["reset", &schema_path, key]);
        }
    }

    let mut merged = others;
    merged.extend(new_paths);
    if merged != current {
        let list = format!(
            "[{}]",
            merged
                .iter()
                .map(|p| gvariant_quote(p))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let value = if merged.is_empty() {
            "@as []".to_string()
        } else {
            list
        };
        if gsettings(&["set", MEDIA_KEYS_SCHEMA, "custom-keybindings", &value]).is_none() {
            bail!("could not update the custom-keybindings list");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Portal backend
// ---------------------------------------------------------------------------------------------

fn portal_global_shortcuts_available() -> bool {
    static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock()
        && let Some((at, v)) = *guard
        && at.elapsed() < Duration::from_secs(30)
    {
        return v;
    }
    let available = (|| -> Option<bool> {
        let conn = zbus::blocking::Connection::session().ok()?;
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
        )
        .ok()?;
        let version: u32 = proxy.get_property("version").ok()?;
        Some(version >= 1)
    })()
    .unwrap_or(false);
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), available));
    }
    available
}

type PortalSession = ashpd::desktop::Session<GlobalShortcuts>;

async fn portal_loop(ctx: Arc<AppContext>, mut rx: UnboundedReceiver<PortalCmd>) {
    let mut current: Option<(GlobalShortcuts, PortalSession, tokio::task::JoinHandle<()>)> = None;
    while let Some(cmd) = rx.recv().await {
        if let Some((_, session, task)) = current.take() {
            task.abort();
            let _ = session.close().await;
        }
        match cmd {
            PortalCmd::Release => {}
            PortalCmd::Bind(entries, done) => match portal_bind(ctx.clone(), &entries).await {
                Ok((gs, session, task)) => {
                    let n = entries.len();
                    current = Some((gs, session, task));
                    done(Ok(n));
                }
                Err(err) => done(Err(err.to_string())),
            },
        }
    }
}

async fn portal_bind(
    ctx: Arc<AppContext>,
    entries: &[ShortcutEntry],
) -> Result<(GlobalShortcuts, PortalSession, tokio::task::JoinHandle<()>)> {
    let gs = GlobalShortcuts::new()
        .await
        .context("GlobalShortcuts portal")?;
    let session = gs
        .create_session(Default::default())
        .await
        .context("creating shortcut session")?;
    let shortcuts: Vec<NewShortcut> = entries
        .iter()
        .map(|e| {
            let trigger = portal_trigger(&e.config);
            NewShortcut::new(e.slug.clone(), e.title.clone()).preferred_trigger(trigger.as_str())
        })
        .collect();
    let request = gs
        .bind_shortcuts(&session, &shortcuts, None, Default::default())
        .await
        .context("binding shortcuts")?;
    let bound = request.response().map_err(|e| anyhow!("{e}"))?;
    if bound.shortcuts().is_empty() {
        bail!("the portal accepted no shortcuts");
    }
    let mut stream = Box::pin(
        gs.receive_activated()
            .await
            .context("subscribing to Activated")?,
    );
    let task = tokio::spawn(async move {
        while let Some(activated) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let id = activated.shortcut_id().to_string();
            GlobalHotkeyManager::dispatch_trigger_slug(&ctx, &id);
        }
    });
    Ok((gs, session, task))
}

// ---------------------------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------------------------

static CHANGE_COUNTER: AtomicU64 = AtomicU64::new(0);
static GDK_HOOKED: AtomicBool = AtomicBool::new(false);
static GDK_HOOK_REQUESTED: AtomicBool = AtomicBool::new(false);
static POLL_SIGNATURE: Mutex<Option<u64>> = Mutex::new(None);

/// Runs `f` on the GLib main thread and waits (≤ 3 s) for its result. Runs inline when already there.
fn on_main<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let context = glib::MainContext::default();
    if context.is_owner() {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    context.invoke(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(3)).ok()
}

fn is_main_thread() -> bool {
    glib::MainContext::default().is_owner()
}

fn ensure_gdk_hook() {
    if GDK_HOOK_REQUESTED.swap(true, Ordering::SeqCst) {
        return;
    }
    glib::MainContext::default().invoke(|| {
        if let Some(display) = gdk::Display::default() {
            display.clipboard().connect_changed(|_| {
                CHANGE_COUNTER.fetch_add(1, Ordering::SeqCst);
            });
            GDK_HOOKED.store(true, Ordering::SeqCst);
        }
    });
}

fn gdk_set_content(parts: Vec<(&'static str, Vec<u8>)>) -> bool {
    on_main(move || {
        let Some(display) = gdk::Display::default() else {
            return false;
        };
        let providers: Vec<gdk::ContentProvider> = parts
            .iter()
            .map(|(mime, data)| {
                gdk::ContentProvider::for_bytes(mime, &glib::Bytes::from_owned(data.clone()))
            })
            .collect();
        let provider = if providers.len() == 1 {
            providers[0].clone()
        } else {
            gdk::ContentProvider::new_union(&providers)
        };
        display.clipboard().set_content(Some(&provider)).is_ok()
    })
    .unwrap_or(false)
}

fn gdk_set_text(text: String) -> bool {
    on_main(move || match gdk::Display::default() {
        Some(display) => {
            display.clipboard().set_text(&text);
            true
        }
        None => false,
    })
    .unwrap_or(false)
}

/// Reads the clipboard texture through GDK (never call from the main thread).
fn gdk_read_png() -> Option<Vec<u8>> {
    if is_main_thread() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<u8>>>();
    glib::MainContext::default().invoke(move || {
        let Some(display) = gdk::Display::default() else {
            let _ = tx.send(None);
            return;
        };
        let clipboard = display.clipboard();
        if !clipboard
            .formats()
            .contains_type(gdk::Texture::static_type())
        {
            let _ = tx.send(None);
            return;
        }
        clipboard.read_texture_async(None::<&gio::Cancellable>, move |res| {
            let png = res
                .ok()
                .flatten()
                .map(|texture| texture.save_to_png_bytes().to_vec());
            let _ = tx.send(png);
        });
    });
    rx.recv_timeout(Duration::from_secs(3)).ok().flatten()
}

fn pipe_to_command(program: &str, args: &[&str], data: &[u8]) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(data).is_err()
    {
        let _ = child.kill();
        return false;
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                return false;
            }
        }
    }
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
    Ok(out)
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.len().hash(&mut h);
    let step = (bytes.len() / 4096).max(1);
    for b in bytes.iter().step_by(step) {
        b.hash(&mut h);
    }
    h.finish()
}

/// System clipboard facade (GDK on the main loop, `wl-copy`/`wl-paste` and `arboard` fallbacks).
pub struct SystemClipboard;

impl SystemClipboard {
    fn bump_after_write(before: u64) -> u64 {
        if GDK_HOOKED.load(Ordering::SeqCst) {
            let deadline = Instant::now() + Duration::from_millis(300);
            while CHANGE_COUNTER.load(Ordering::SeqCst) == before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if CHANGE_COUNTER.load(Ordering::SeqCst) != before {
                return CHANGE_COUNTER.load(Ordering::SeqCst);
            }
        }
        CHANGE_COUNTER.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Monotonic counter that changes whenever the clipboard content changes.
    pub fn change_count() -> u64 {
        ensure_gdk_hook();
        if GDK_HOOKED.load(Ordering::SeqCst) {
            return CHANGE_COUNTER.load(Ordering::SeqCst);
        }
        // Fallback: poll a cheap content signature.
        let signature = (|| -> Option<u64> {
            let mut cb = arboard::Clipboard::new().ok()?;
            if let Ok(text) = cb.get_text() {
                return Some(hash_bytes(text.as_bytes()));
            }
            if let Ok(img) = cb.get_image() {
                return Some(
                    hash_bytes(&img.bytes) ^ ((img.width as u64) << 32 | img.height as u64),
                );
            }
            None
        })()
        .unwrap_or(0);
        if let Ok(mut last) = POLL_SIGNATURE.lock() {
            match *last {
                None => *last = Some(signature),
                Some(prev) if prev != signature => {
                    *last = Some(signature);
                    CHANGE_COUNTER.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
        CHANGE_COUNTER.load(Ordering::SeqCst)
    }

    /// Copies a captured image file honoring the “clipboard content” preference.
    pub fn copy_captured_image(
        ctx: &AppContext,
        path: &Path,
        option: ClipboardImageContentOption,
    ) -> Result<u64> {
        let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let is_png = raw.starts_with(&[0x89, b'P', b'N', b'G']);
        let png = if is_png {
            raw
        } else {
            let decoded = image::load_from_memory(&raw)
                .with_context(|| format!("decoding {}", path.display()))?
                .to_rgba8();
            encode_png(&decoded)?
        };
        ensure_gdk_hook();
        let before = CHANGE_COUNTER.load(Ordering::SeqCst);
        match option {
            ClipboardImageContentOption::ImageOnly => {
                Self::write_png(&png)?;
                if let Ok(mut set) = ctx.active_clipboard_paths.write() {
                    set.clear();
                }
            }
            ClipboardImageContentOption::ImageAndFile => {
                let absolute = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                let uri = path_to_file_uri(&absolute);
                let copied = format!("copy\n{uri}");
                let ok = gdk_set_content(vec![
                    ("image/png", png.clone()),
                    ("text/uri-list", format!("{uri}\r\n").into_bytes()),
                    ("x-special/gnome-copied-files", copied.into_bytes()),
                    (
                        "text/plain;charset=utf-8",
                        absolute.to_string_lossy().into_owned().into_bytes(),
                    ),
                ]);
                if !ok {
                    Self::write_png(&png)?;
                }
                if let Ok(mut set) = ctx.active_clipboard_paths.write() {
                    set.clear();
                    if ok {
                        set.insert(path.to_path_buf());
                        set.insert(absolute);
                    }
                }
            }
        }
        Ok(Self::bump_after_write(before))
    }

    fn write_png(png: &[u8]) -> Result<()> {
        if gdk_set_content(vec![("image/png", png.to_vec())]) {
            return Ok(());
        }
        if command_exists("wl-copy")
            && std::env::var_os("WAYLAND_DISPLAY").is_some()
            && pipe_to_command("wl-copy", &["--type", "image/png"], png)
        {
            return Ok(());
        }
        if command_exists("xclip")
            && pipe_to_command(
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-i"],
                png,
            )
        {
            return Ok(());
        }
        let rgba = image::load_from_memory(png)?.to_rgba8();
        let mut cb =
            arboard::Clipboard::new().map_err(|e| anyhow!("clipboard unavailable: {e}"))?;
        cb.set_image(arboard::ImageData {
            width: rgba.width() as usize,
            height: rgba.height() as usize,
            bytes: std::borrow::Cow::Owned(rgba.into_raw()),
        })
        .map_err(|e| anyhow!("clipboard image write failed: {e}"))?;
        Ok(())
    }

    pub fn copy_png_bytes(png: &[u8]) -> Result<u64> {
        if png.is_empty() {
            bail!("empty PNG payload");
        }
        ensure_gdk_hook();
        let before = CHANGE_COUNTER.load(Ordering::SeqCst);
        Self::write_png(png)?;
        Ok(Self::bump_after_write(before))
    }

    /// Copies `path` as a file (uri-list + GNOME copied-files) so it can be pasted in file managers.
    pub fn copy_file_uri(ctx: &AppContext, path: &Path) -> Result<u64> {
        let absolute = path
            .canonicalize()
            .with_context(|| format!("{} does not exist", path.display()))?;
        let uri = path_to_file_uri(&absolute);
        ensure_gdk_hook();
        let before = CHANGE_COUNTER.load(Ordering::SeqCst);
        let ok = gdk_set_content(vec![
            ("text/uri-list", format!("{uri}\r\n").into_bytes()),
            (
                "x-special/gnome-copied-files",
                format!("copy\n{uri}").into_bytes(),
            ),
            (
                "text/plain;charset=utf-8",
                absolute.to_string_lossy().into_owned().into_bytes(),
            ),
        ]) || (command_exists("wl-copy")
            && pipe_to_command(
                "wl-copy",
                &["--type", "text/uri-list"],
                format!("{uri}\r\n").as_bytes(),
            ))
            || (command_exists("xclip")
                && pipe_to_command(
                    "xclip",
                    &["-selection", "clipboard", "-t", "text/uri-list", "-i"],
                    format!("{uri}\r\n").as_bytes(),
                ));
        if !ok {
            bail!("no clipboard backend accepted the file reference");
        }
        if let Ok(mut set) = ctx.active_clipboard_paths.write() {
            set.clear();
            set.insert(path.to_path_buf());
            set.insert(absolute);
        }
        Ok(Self::bump_after_write(before))
    }

    pub fn copy_text(text: &str) -> Result<u64> {
        ensure_gdk_hook();
        let before = CHANGE_COUNTER.load(Ordering::SeqCst);
        let ok = gdk_set_text(text.to_string())
            || (command_exists("wl-copy")
                && std::env::var_os("WAYLAND_DISPLAY").is_some()
                && pipe_to_command("wl-copy", &[], text.as_bytes()))
            || arboard::Clipboard::new()
                .and_then(|mut cb| cb.set_text(text.to_string()))
                .is_ok();
        if !ok {
            bail!("no clipboard backend accepted the text");
        }
        Ok(Self::bump_after_write(before))
    }

    /// Reads an image from the clipboard, if one is present.
    pub fn read_image_rgba() -> Option<RgbaImage> {
        if let Some(png) = gdk_read_png()
            && let Ok(img) = image::load_from_memory(&png)
        {
            return Some(img.to_rgba8());
        }
        if let Ok(mut cb) = arboard::Clipboard::new()
            && let Ok(data) = cb.get_image()
            && let Some(img) = RgbaImage::from_raw(
                data.width as u32,
                data.height as u32,
                data.bytes.into_owned(),
            )
        {
            return Some(img);
        }
        if command_exists("wl-paste") && std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let bytes = run_bytes(
                "wl-paste",
                &["--no-newline", "--type", "image/png"],
                None,
                Duration::from_secs(3),
            )?;
            return image::load_from_memory(&bytes).ok().map(|i| i.to_rgba8());
        }
        None
    }

    /// Paths currently referenced by the clipboard (so cleanup never deletes them).
    pub fn active_paths(ctx: &AppContext) -> HashSet<PathBuf> {
        ctx.active_clipboard_paths
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_conversions() {
        let cfg = ShortcutConfig::new("4", ModifierMask::SUPER | ModifierMask::SHIFT);
        assert_eq!(gtk_accelerator(&cfg), "<Shift><Super>4");
        assert_eq!(portal_trigger(&cfg), "SHIFT+LOGO+4");
        assert_eq!(canonical_for_config(&cfg).unwrap(), "shift+super+4");
        assert_eq!(
            canonical_from_gtk("<Super><Shift>4").unwrap(),
            "shift+super+4"
        );
        assert_eq!(
            canonical_from_gtk("<Primary><Alt>Delete").unwrap(),
            "alt+control+delete"
        );
        assert!(canonical_from_gtk("").is_none());
        let space = ShortcutConfig::new("Space", ModifierMask::SUPER | ModifierMask::SHIFT);
        assert_eq!(gtk_accelerator(&space), "<Shift><Super>space");
    }

    #[test]
    fn gsettings_value_parsing() {
        let v = "['<Super>Print', '<Shift>Print']";
        assert_eq!(
            parse_gsettings_strings(v),
            vec!["<Super>Print", "<Shift>Print"]
        );
        assert!(parse_gsettings_strings("@as []").is_empty());
        assert_eq!(gvariant_quote("it's"), "'it\\'s'");
    }

    #[test]
    fn slug_resolution_covers_cli_and_config_keys() {
        for kind in GlobalShortcutKind::ALL {
            let slug = GlobalHotkeyManager::slug_for_kind(kind);
            assert!(
                !matches!(resolve_slug(&slug, true), SlugResolution::Unknown),
                "slug {slug} for {kind:?} must be recognised"
            );
            assert!(
                !matches!(
                    resolve_slug(kind.config_key(), true),
                    SlugResolution::Unknown
                ),
                "config key {} must be recognised",
                kind.config_key()
            );
        }
        for slug in [
            "capture-area",
            "capture-fullscreen",
            "capture-window",
            "capture-scrolling",
            "capture-ocr",
            "record-screen",
            "file-picker",
            "Capture_Area",
        ] {
            assert!(
                !matches!(resolve_slug(slug, false), SlugResolution::Unknown),
                "{slug}"
            );
        }
        assert!(matches!(
            resolve_slug("nonsense", false),
            SlugResolution::Unknown
        ));
        // Recording-only shortcuts are ignored while idle.
        assert!(matches!(
            resolve_slug("pause-resume-recording", false),
            SlugResolution::Ignored
        ));
        assert!(matches!(
            resolve_slug("pause-resume-recording", true),
            SlugResolution::Action(AppAction::PauseResumeRecording)
        ));
        assert!(matches!(
            resolve_slug("record-screen", true),
            SlugResolution::Action(AppAction::StopRecording)
        ));
        assert!(matches!(
            resolve_slug("automation:1234", false),
            SlugResolution::Action(AppAction::RunAutomation { .. })
        ));
    }
}
