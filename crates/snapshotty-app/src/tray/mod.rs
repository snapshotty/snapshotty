//! StatusNotifierItem system tray (`ksni`): Cairo-drawn icons with state badges, a live recording clock in the
//! title, left-click behavior and a context menu driven by `prefs.menu_bar` and `ctx.automations`.

mod controls;
mod icons;
mod menu;

pub use controls::ControlClick;
pub use icons::{ControlGlyph, IconBadge, render_control_icon, render_icon};
pub use menu::{BlueprintEntry, MenuAction, MenuInputs, build_blueprint, format_elapsed_title};

use crate::state::{AppAction, AppContext};
use anyhow::{Context as _, Result};
use controls::RecordingControls;
use icons::{CustomIconCache, ICON_SIZES};
use snapshotty_config::{MenuBarIconStyle, MenuBarItemKind};
use snapshotty_core::{DiagnosticLogCategory, DiagnosticLogLevel};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::broadcast::error::TryRecvError;
use uuid::Uuid;

/// Snapshot of everything the tray renders. The ticker only pushes to the D-Bus service when this changes.
#[derive(Debug, Clone, PartialEq)]
struct TrayViewState {
    show_icon: bool,
    recording: bool,
    paused: bool,
    show_clock: bool,
    elapsed_secs: u64,
    cli_active: bool,
    ocr_active: bool,
    icon_style: MenuBarIconStyle,
    custom_icon_mtime: Option<SystemTime>,
    show_item_icons: bool,
    item_order: Vec<MenuBarItemKind>,
    hidden_items: BTreeSet<MenuBarItemKind>,
    hover_bar_visible: bool,
    automations: Vec<(Uuid, String)>,
}

impl TrayViewState {
    fn title(&self) -> String {
        if self.recording && self.show_clock {
            format_elapsed_title(self.elapsed_secs, self.paused)
        } else {
            "Snapshotty".to_string()
        }
    }

    fn tooltip_title(&self) -> String {
        if self.recording {
            let clock = format_elapsed_title(self.elapsed_secs, false);
            if self.paused {
                format!("Snapshotty – Paused {clock}")
            } else {
                format!("Snapshotty – Recording {clock}")
            }
        } else {
            "Snapshotty".to_string()
        }
    }

    fn badge(&self) -> IconBadge {
        IconBadge::from_flags(
            self.recording,
            self.paused,
            self.ocr_active,
            self.cli_active,
        )
    }

    fn menu_inputs(&self) -> MenuInputs {
        MenuInputs {
            recording: self.recording,
            paused: self.paused,
            elapsed_secs: self.elapsed_secs,
            item_order: self.item_order.clone(),
            hidden_items: self.hidden_items.clone(),
            show_item_icons: self.show_item_icons,
            automations: self.automations.clone(),
        }
    }
}

/// The `ksni::Tray` model living on the StatusNotifier service thread.
struct SnapshottyTray {
    ctx: Arc<AppContext>,
    view: TrayViewState,
    icons: Vec<ksni::Icon>,
}

impl ksni::Tray for SnapshottyTray {
    fn id(&self) -> String {
        "snapshotty".to_string()
    }

    fn title(&self) -> String {
        self.view.title()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn status(&self) -> ksni::Status {
        if self.view.show_icon {
            ksni::Status::Active
        } else {
            ksni::Status::Passive
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.view.tooltip_title(),
            ..Default::default()
        }
    }

    /// `Activate` (a double-click on GNOME's AppIndicator host, where a single click opens the menu):
    /// stops and saves any running recording, otherwise starts an area capture.
    fn activate(&mut self, _x: i32, _y: i32) {
        if self.ctx.is_recording.load(Ordering::SeqCst) {
            self.ctx.dispatch(AppAction::StopRecording);
        } else {
            self.ctx.dispatch(AppAction::CaptureArea {
                initial_window_mode: false,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            });
        }
    }

    /// Middle click: toggle the history panel.
    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        self.ctx.dispatch(AppAction::ToggleHistory);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let ctx = Arc::clone(&self.ctx);
        let dispatch: Arc<dyn Fn(&MenuAction) + Send + Sync> =
            Arc::new(move |action| match action {
                MenuAction::App(a) => ctx.dispatch(a.clone()),
                MenuAction::OpenUrl(url) => AppContext::open_url(url),
            });
        menu::into_ksni_items(build_blueprint(&self.view.menu_inputs()), dispatch)
    }
}

struct Inner {
    ctx: Arc<AppContext>,
    handle: ksni::Handle<SnapshottyTray>,
    last: Mutex<TrayViewState>,
    icon_cache: Mutex<Option<(IconKey, Vec<ksni::Icon>)>>,
    custom: Mutex<CustomIconCache>,
    /// Pause/resume + stop buttons shown beside the icon while recording.
    controls: Mutex<RecordingControls>,
    stop: AtomicBool,
}

type IconKey = (MenuBarIconStyle, IconBadge, Option<SystemTime>);

impl Inner {
    fn build_view(&self) -> TrayViewState {
        let prefs = self.ctx.prefs();
        let recording = self.ctx.is_recording.load(Ordering::SeqCst);
        let paused = recording && self.ctx.is_recording_paused.load(Ordering::SeqCst);
        let show_clock = prefs.recording.recording_show_time_on_menu_bar;
        let elapsed_secs = if recording {
            self.ctx
                .recording_elapsed_secs
                .lock()
                .map(|g| *g)
                .unwrap_or(0)
        } else {
            0
        };
        let custom_icon_mtime = if prefs.menu_bar.icon_style == MenuBarIconStyle::Custom {
            CustomIconCache::mtime_of(&self.ctx.paths.custom_menu_bar_icon())
        } else {
            None
        };
        let automations = self
            .ctx
            .automations
            .read()
            .map(|store| {
                store
                    .automations()
                    .iter()
                    .filter(|a| a.enabled && !a.needs_review)
                    .map(|a| (a.id, a.display_name().to_string()))
                    .collect()
            })
            .unwrap_or_default();

        TrayViewState {
            show_icon: prefs.general.show_menu_bar_icon,
            recording,
            paused,
            show_clock,
            // The clock only matters while recording and displayed; otherwise keep the state stable.
            elapsed_secs,
            cli_active: self.ctx.is_cli_active.load(Ordering::SeqCst),
            ocr_active: self.ctx.is_ocr_processing.load(Ordering::SeqCst),
            icon_style: prefs.menu_bar.icon_style,
            custom_icon_mtime,
            show_item_icons: prefs.menu_bar.show_item_icons,
            item_order: prefs.menu_bar.item_order.clone(),
            hidden_items: prefs.menu_bar.hidden_items.clone(),
            hover_bar_visible: prefs.recording.recording_hover_bar_visible,
            automations,
        }
    }

    fn icons_for(&self, view: &TrayViewState) -> Vec<ksni::Icon> {
        let key: IconKey = (view.icon_style, view.badge(), view.custom_icon_mtime);
        if let Ok(cache) = self.icon_cache.lock()
            && let Some((cached_key, icons)) = cache.as_ref()
            && *cached_key == key
        {
            return icons.clone();
        }
        let icons: Vec<ksni::Icon> = {
            let mut custom = self.custom.lock().unwrap_or_else(|p| p.into_inner());
            let path = self.ctx.paths.custom_menu_bar_icon();
            let image = if view.icon_style == MenuBarIconStyle::Custom {
                custom.get(&path).cloned()
            } else {
                None
            };
            ICON_SIZES
                .iter()
                .map(|&size| render_icon(view.icon_style, view.badge(), image.as_ref(), size))
                .collect()
        };
        if let Ok(mut cache) = self.icon_cache.lock() {
            *cache = Some((key, icons.clone()));
        }
        icons
    }

    /// Pushes the current state to the service when it changed (or `force`).
    fn push(&self, force: bool) {
        let view = self.build_view();
        self.controls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sync(view.recording, view.paused);
        {
            let last = self.last.lock().unwrap_or_else(|p| p.into_inner());
            if !force && *last == view {
                return;
            }
        }
        let icons = self.icons_for(&view);
        let view_for_tray = view.clone();
        self.handle.update(move |tray| {
            tray.view = view_for_tray;
            tray.icons = icons;
        });
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = view;
    }

    fn hide_controls(&self) {
        self.controls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hide();
    }

    fn log(&self, level: DiagnosticLogLevel, message: &str) {
        self.ctx
            .logger
            .log(level, DiagnosticLogCategory::System, message, Some("tray"));
    }
}

/// Handle to the running system tray. Cheap to clone-share via `Arc`; safe to call from any thread.
pub struct SystemTrayHandle {
    inner: Arc<Inner>,
}

impl SystemTrayHandle {
    /// Starts the StatusNotifierItem service and the 1 s state ticker.
    ///
    /// A desktop without a StatusNotifier host is not an error: the service keeps running and the item
    /// appears whenever a host shows up.
    pub fn spawn(ctx: Arc<AppContext>) -> Result<Self> {
        let initial = {
            // Build the first view with a throwaway Inner-less path to avoid needing the handle yet.
            let prefs = ctx.prefs();
            TrayViewState {
                show_icon: prefs.general.show_menu_bar_icon,
                recording: false,
                paused: false,
                show_clock: prefs.recording.recording_show_time_on_menu_bar,
                elapsed_secs: 0,
                cli_active: false,
                ocr_active: false,
                icon_style: prefs.menu_bar.icon_style,
                custom_icon_mtime: None,
                show_item_icons: prefs.menu_bar.show_item_icons,
                item_order: prefs.menu_bar.item_order.clone(),
                hidden_items: prefs.menu_bar.hidden_items.clone(),
                hover_bar_visible: prefs.recording.recording_hover_bar_visible,
                automations: Vec::new(),
            }
        };

        let tray = SnapshottyTray {
            ctx: Arc::clone(&ctx),
            view: initial,
            icons: Vec::new(),
        };
        let service = ksni::TrayService::new(tray);
        let handle = service.handle();

        let inner = Arc::new(Inner {
            ctx: Arc::clone(&ctx),
            handle,
            // Differs from any real state on the first tick so the full state is pushed immediately.
            last: Mutex::new(TrayViewState {
                show_icon: false,
                recording: false,
                paused: false,
                show_clock: false,
                elapsed_secs: u64::MAX,
                cli_active: false,
                ocr_active: false,
                icon_style: MenuBarIconStyle::Default,
                custom_icon_mtime: None,
                show_item_icons: false,
                item_order: Vec::new(),
                hidden_items: BTreeSet::new(),
                hover_bar_visible: false,
                automations: Vec::new(),
            }),
            icon_cache: Mutex::new(None),
            custom: Mutex::new(CustomIconCache::default()),
            controls: Mutex::new(RecordingControls::new(Arc::clone(&ctx))),
            stop: AtomicBool::new(false),
        });

        // Service thread: owns the D-Bus connection. Failures are logged, never fatal.
        let service_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("snapshotty-tray-service".into())
            .spawn(move || {
                if let Err(err) = service.run() {
                    service_inner.log(
                        DiagnosticLogLevel::Err,
                        &format!("StatusNotifierItem service stopped: {err}"),
                    );
                }
            })
            .context("could not start the tray service thread")?;

        // Ticker thread: pushes state changes once per second and listens for Quit.
        let ticker_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("snapshotty-tray-ticker".into())
            .spawn(move || ticker_loop(ticker_inner))
            .context("could not start the tray ticker thread")?;

        inner.push(true);
        Ok(Self { inner })
    }

    /// Rebuilds and pushes the tray immediately (call after preferences or automation edits).
    pub fn refresh(&self) {
        self.inner.push(true);
    }

    /// Stops the ticker and tears the StatusNotifierItem down.
    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.hide_controls();
        self.inner.handle.shutdown();
    }
}

impl Drop for SystemTrayHandle {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
    }
}

fn ticker_loop(inner: Arc<Inner>) {
    let mut actions = inner.ctx.action_tx.subscribe();
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        loop {
            match actions.try_recv() {
                Ok(AppAction::Quit) => {
                    inner.stop.store(true, Ordering::SeqCst);
                    inner.hide_controls();
                    inner.handle.shutdown();
                    return;
                }
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => {
                    inner.hide_controls();
                    inner.handle.shutdown();
                    return;
                }
            }
        }
        inner.push(false);
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> TrayViewState {
        TrayViewState {
            show_icon: true,
            recording: false,
            paused: false,
            show_clock: true,
            elapsed_secs: 0,
            cli_active: false,
            ocr_active: false,
            icon_style: MenuBarIconStyle::Default,
            custom_icon_mtime: None,
            show_item_icons: false,
            item_order: MenuBarItemKind::default_order(),
            hidden_items: BTreeSet::new(),
            hover_bar_visible: true,
            automations: Vec::new(),
        }
    }

    #[test]
    fn title_shows_live_clock_only_while_recording() {
        let mut v = view();
        assert_eq!(v.title(), "Snapshotty");
        v.recording = true;
        v.elapsed_secs = 12;
        assert_eq!(v.title(), "00:12");
        v.paused = true;
        assert_eq!(v.title(), "|| 00:12");
        v.show_clock = false;
        assert_eq!(v.title(), "Snapshotty");
    }

    #[test]
    fn tooltip_and_badge_follow_state() {
        let mut v = view();
        assert_eq!(v.badge(), IconBadge::None);
        v.recording = true;
        v.elapsed_secs = 5;
        assert_eq!(v.tooltip_title(), "Snapshotty – Recording 00:05");
        assert_eq!(v.badge(), IconBadge::Recording);
        v.paused = true;
        assert_eq!(v.tooltip_title(), "Snapshotty – Paused 00:05");
        assert_eq!(v.badge(), IconBadge::Paused);
    }
}
