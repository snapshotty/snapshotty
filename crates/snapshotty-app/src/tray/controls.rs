//! One-click recording controls (pause/resume + stop & save) shown beside the Snapshotty tray icon while
//! a recording is active.
//!
//! Preferred path: the Snapshotty GNOME Shell extension draws real panel buttons right after the tray
//! icon and reports clicks through the `RecordingControlActivated` signal. GNOME's AppIndicator host only
//! forwards a left click to a StatusNotifierItem on double-click, so separate tray items cannot act as
//! one-click buttons there. When the extension is not answering (other desktops, or an older extension
//! still loaded), two extra StatusNotifierItems are shown instead.

use super::icons::{ControlGlyph, ICON_SIZES, render_control_icon};
use crate::state::{AppAction, AppContext};
use snapshotty_core::{DiagnosticLogCategory, DiagnosticLogLevel};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};

const SHELL_BUS: &str = "app.snapshotty.ShellBridge";
const SHELL_PATH: &str = "/app/snapshotty/ShellBridge";
const CLICK_SIGNAL: &str = "RecordingControlActivated";

/// A click on one of the controls, as reported by the shell extension or a fallback tray item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlClick {
    Pause,
    Resume,
    Stop,
}

impl ControlClick {
    pub fn parse(action: &str) -> Option<Self> {
        match action {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "stop" => Some(Self::Stop),
            _ => None,
        }
    }

    /// The app action for this click given the live state. A pause/resume click that no longer matches
    /// the recorder (e.g. it was toggled from the HUD meanwhile) is ignored rather than toggling back.
    pub fn action(self, recording: bool, paused: bool) -> Option<AppAction> {
        if !recording {
            return None;
        }
        match self {
            Self::Pause if !paused => Some(AppAction::PauseResumeRecording),
            Self::Resume if paused => Some(AppAction::PauseResumeRecording),
            Self::Stop => Some(AppAction::StopRecording),
            _ => None,
        }
    }
}

fn handle_click(ctx: &AppContext, click: ControlClick) {
    let recording = ctx.is_recording.load(Ordering::SeqCst);
    let paused = ctx.is_recording_paused.load(Ordering::SeqCst);
    if let Some(action) = click.action(recording, paused) {
        ctx.dispatch(action);
    }
}

// -----------------------------------------------------------------------------
// Fallback StatusNotifierItems
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlKind {
    PauseResume,
    Stop,
}

struct ControlTray {
    ctx: Arc<AppContext>,
    kind: ControlKind,
    paused: bool,
}

impl ControlTray {
    fn glyph(&self) -> ControlGlyph {
        match (self.kind, self.paused) {
            (ControlKind::Stop, _) => ControlGlyph::Stop,
            (ControlKind::PauseResume, false) => ControlGlyph::Pause,
            (ControlKind::PauseResume, true) => ControlGlyph::Resume,
        }
    }

    fn label(&self) -> &'static str {
        match self.glyph() {
            ControlGlyph::Pause => "Pause recording",
            ControlGlyph::Resume => "Resume recording",
            ControlGlyph::Stop => "Stop and save recording",
        }
    }
}

impl ksni::Tray for ControlTray {
    fn id(&self) -> String {
        match self.kind {
            ControlKind::PauseResume => "snapshotty-recording-pause".into(),
            ControlKind::Stop => "snapshotty-recording-stop".into(),
        }
    }

    fn title(&self) -> String {
        self.label().into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let glyph = self.glyph();
        ICON_SIZES
            .iter()
            .map(|&size| render_control_icon(glyph, size))
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.label().into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let click = match self.glyph() {
            ControlGlyph::Pause => ControlClick::Pause,
            ControlGlyph::Resume => ControlClick::Resume,
            ControlGlyph::Stop => ControlClick::Stop,
        };
        handle_click(&self.ctx, click);
    }
}

fn spawn_control_tray(
    ctx: &Arc<AppContext>,
    kind: ControlKind,
    paused: bool,
) -> Option<ksni::Handle<ControlTray>> {
    let service = ksni::TrayService::new(ControlTray {
        ctx: Arc::clone(ctx),
        kind,
        paused,
    });
    let handle = service.handle();
    std::thread::Builder::new()
        .name("snapshotty-rec-control".into())
        .spawn(move || {
            let _ = service.run();
        })
        .ok()?;
    Some(handle)
}

// -----------------------------------------------------------------------------
// Controller
// -----------------------------------------------------------------------------

enum Shown {
    Shell,
    Tray {
        pause: ksni::Handle<ControlTray>,
        stop: ksni::Handle<ControlTray>,
        paused: bool,
    },
}

/// Keeps the controls in step with the recording state. Driven from the tray ticker thread.
pub struct RecordingControls {
    ctx: Arc<AppContext>,
    conn: Option<Connection>,
    listening: bool,
    shown: Option<Shown>,
}

impl RecordingControls {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self {
            ctx,
            conn: None,
            listening: false,
            shown: None,
        }
    }

    fn connection(&mut self) -> Option<Connection> {
        if self.conn.is_none() {
            self.conn = zbus::blocking::connection::Builder::session()
                .ok()?
                .method_timeout(Duration::from_secs(2))
                .build()
                .ok();
        }
        self.conn.clone()
    }

    fn shell_call<B>(&mut self, method: &str, body: &B) -> bool
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let Some(conn) = self.connection() else {
            return false;
        };
        let Ok(proxy) = Proxy::new(&conn, SHELL_BUS, SHELL_PATH, SHELL_BUS) else {
            return false;
        };
        proxy.call::<_, _, ()>(method, body).is_ok()
    }

    /// Subscribes once to the extension's click signal; the subscription follows the bus name, so it keeps
    /// working when the extension is reloaded.
    fn ensure_listener(&mut self) {
        if self.listening {
            return;
        }
        let Some(conn) = self.connection() else {
            return;
        };
        let ctx = Arc::clone(&self.ctx);
        let started = std::thread::Builder::new()
            .name("snapshotty-rec-controls".into())
            .spawn(move || {
                let Ok(proxy) = Proxy::new(&conn, SHELL_BUS, SHELL_PATH, SHELL_BUS) else {
                    return;
                };
                let Ok(signals) = proxy.receive_signal(CLICK_SIGNAL) else {
                    return;
                };
                for msg in signals {
                    let Ok(action) = msg.body().deserialize::<String>() else {
                        continue;
                    };
                    if let Some(click) = ControlClick::parse(&action) {
                        handle_click(&ctx, click);
                    }
                }
            });
        match started {
            Ok(_) => self.listening = true,
            Err(err) => self.ctx.logger.log(
                DiagnosticLogLevel::Err,
                DiagnosticLogCategory::System,
                &format!("could not start the recording-controls listener: {err}"),
                Some("tray"),
            ),
        }
    }

    /// Shows, updates or hides the controls. Cheap to call every tick: the shell call is idempotent and
    /// re-creates the buttons if the extension was reloaded mid-recording.
    pub fn sync(&mut self, recording: bool, paused: bool) {
        if !recording {
            self.hide();
            return;
        }
        // Listen before showing so the first click is never missed.
        self.ensure_listener();
        if self.shell_call("ShowRecordingControls", &(paused,)) {
            if let Some(Shown::Tray { pause, stop, .. }) = self.shown.take() {
                pause.shutdown();
                stop.shutdown();
            }
            self.shown = Some(Shown::Shell);
            return;
        }
        match &mut self.shown {
            Some(Shown::Tray {
                pause,
                paused: shown_paused,
                ..
            }) => {
                if *shown_paused != paused {
                    *shown_paused = paused;
                    pause.update(move |t| t.paused = paused);
                }
            }
            _ => {
                // Register stop first: the AppIndicator host inserts each new item at the same slot, so
                // this ends up as [pause][stop] next to the main icon.
                let stop = spawn_control_tray(&self.ctx, ControlKind::Stop, paused);
                let pause = spawn_control_tray(&self.ctx, ControlKind::PauseResume, paused);
                if let (Some(pause), Some(stop)) = (pause, stop) {
                    self.shown = Some(Shown::Tray {
                        pause,
                        stop,
                        paused,
                    });
                }
            }
        }
    }

    pub fn hide(&mut self) {
        match self.shown.take() {
            Some(Shown::Shell) => {
                self.shell_call("HideRecordingControls", &());
            }
            Some(Shown::Tray { pause, stop, .. }) => {
                pause.shutdown();
                stop.shutdown();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_parse_and_map_to_actions_only_when_state_matches() {
        assert_eq!(ControlClick::parse("pause"), Some(ControlClick::Pause));
        assert_eq!(ControlClick::parse("resume"), Some(ControlClick::Resume));
        assert_eq!(ControlClick::parse("stop"), Some(ControlClick::Stop));
        assert_eq!(ControlClick::parse("bogus"), None);

        let is = |a: Option<AppAction>, want: &str| {
            assert_eq!(a.map(|a| format!("{a:?}")).as_deref(), Some(want));
        };
        is(
            ControlClick::Pause.action(true, false),
            "PauseResumeRecording",
        );
        is(
            ControlClick::Resume.action(true, true),
            "PauseResumeRecording",
        );
        is(ControlClick::Stop.action(true, false), "StopRecording");
        is(ControlClick::Stop.action(true, true), "StopRecording");
        // Stale clicks are ignored instead of toggling the wrong way.
        assert!(ControlClick::Pause.action(true, true).is_none());
        assert!(ControlClick::Resume.action(true, false).is_none());
        // Nothing happens when no recording is running.
        assert!(ControlClick::Stop.action(false, false).is_none());
    }
}
