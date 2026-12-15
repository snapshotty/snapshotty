//! Links an automation run that started a capture to the capture flow that finishes it.
//!
//! A capture-sourced automation asks the app to capture and then waits. The capture flow (screenshot
//! overlay, scrolling HUD, recorder) must report back: [`AutomationCaptureSlot::take_for`] hands
//! the run over so the flow can call `runner.complete(..)` with the captured file, and
//! [`AutomationCaptureSlot::abandon_unless_recording_active`] / `abandon_recording` end it when the
//! capture is cancelled or fails. Without that the waiting worker would never return.

use snapshotty_automations::{AutomationRunner, PostCaptureRouting};
use std::sync::{Arc, Mutex};

/// A capture started on behalf of an automation run.
pub struct PendingAutomationCapture {
    pub runner: Arc<AutomationRunner>,
    pub routing: PostCaptureRouting,
    /// Save the capture to the export folder instead of the temporary captures folder.
    pub save_to_export: bool,
    /// The automation records video (otherwise it takes a screenshot).
    pub is_recording: bool,
}

impl PendingAutomationCapture {
    /// Ends the run as cancelled.
    pub fn abandon(&self) {
        self.runner.abandon(self.routing);
    }

    fn is_still_pending(&self) -> bool {
        self.runner.pending_automation(self.routing).is_some()
    }
}

/// The (at most one) automation capture currently in flight.
#[derive(Default)]
pub struct AutomationCaptureSlot {
    inner: Mutex<Option<PendingAutomationCapture>>,
}

impl AutomationCaptureSlot {
    /// Registers a capture started by an automation. A previous run that never reported back is
    /// abandoned so its waiter is released.
    pub fn set(&self, pending: PendingAutomationCapture) {
        let previous = self.lock().replace(pending);
        if let Some(previous) = previous {
            previous.abandon();
        }
    }

    /// Takes the pending run when it matches the kind of capture that just finished
    /// (`recording == true` for video). Runs that already expired are dropped.
    pub fn take_for(&self, recording: bool) -> Option<PendingAutomationCapture> {
        let mut slot = self.lock();
        if slot.as_ref().is_none_or(|p| p.is_recording != recording) {
            return None;
        }
        slot.take()
            .filter(PendingAutomationCapture::is_still_pending)
    }

    /// Cancels the pending run because the capture was cancelled or failed to start. A recording
    /// that is actually running keeps its run (`recording_active`).
    pub fn abandon_unless_recording_active(&self, recording_active: bool) {
        let mut slot = self.lock();
        if slot
            .as_ref()
            .is_some_and(|p| !(p.is_recording && recording_active))
            && let Some(pending) = slot.take()
        {
            drop(slot);
            pending.abandon();
        }
    }

    /// Cancels a pending recording run (the recording was discarded or failed).
    pub fn abandon_recording(&self) {
        let mut slot = self.lock();
        if slot.as_ref().is_some_and(|p| p.is_recording)
            && let Some(pending) = slot.take()
        {
            drop(slot);
            pending.abandon();
        }
    }

    /// Puts a run taken with [`Self::take_for`] back (e.g. a recording restart).
    pub fn restore(&self, pending: PendingAutomationCapture) {
        self.set(pending);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<PendingAutomationCapture>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_automations::{
        Automation, AutomationCaptureMode, AutomationInvocation, AutomationLaunchOutcome,
        AutomationRunEnvironment, AutomationSource,
    };
    use snapshotty_core::SnapshottyPaths;
    use std::sync::mpsc;
    use std::time::Duration;

    struct NoopEnv;
    impl AutomationRunEnvironment for NoopEnv {}

    fn runner() -> (tempfile::TempDir, Arc<AutomationRunner>) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let paths = SnapshottyPaths::from_roots(base.join("c"), base.join("d"), base.join("s"));
        std::fs::create_dir_all(paths.automation_runs_dir()).unwrap();
        (
            tmp,
            Arc::new(AutomationRunner::new(paths, Arc::new(NoopEnv))),
        )
    }

    /// Begins a run the way the launcher does and returns the pending capture plus the channel the
    /// waiting launcher would block on.
    fn begin(
        runner: &Arc<AutomationRunner>,
        mode: AutomationCaptureMode,
    ) -> (
        PendingAutomationCapture,
        mpsc::Receiver<AutomationLaunchOutcome>,
    ) {
        let (tx, rx) = mpsc::channel();
        let automation = Automation::new(
            "Run",
            AutomationSource::capture_mode(mode, false),
            Vec::new(),
        );
        let routing = runner.begin(
            automation,
            AutomationInvocation::MenuBar,
            Some(Box::new(move |o| {
                let _ = tx.send(o);
            })),
        );
        (
            PendingAutomationCapture {
                runner: runner.clone(),
                routing,
                save_to_export: false,
                is_recording: mode.is_recording(),
            },
            rx,
        )
    }

    #[test]
    fn take_matches_the_kind_of_capture_and_only_once() {
        let (_tmp, runner) = runner();
        let slot = AutomationCaptureSlot::default();
        let (shot, _rx) = begin(&runner, AutomationCaptureMode::Area);
        slot.set(shot);
        assert!(
            slot.take_for(true).is_none(),
            "a recording must not take a screenshot run"
        );
        assert!(slot.take_for(false).is_some());
        assert!(slot.take_for(false).is_none(), "a run is handed over once");
    }

    #[test]
    fn cancelling_releases_the_waiting_launcher() {
        let (_tmp, runner) = runner();
        let slot = AutomationCaptureSlot::default();
        let (shot, rx) = begin(&runner, AutomationCaptureMode::Fullscreen);
        slot.set(shot);
        slot.abandon_unless_recording_active(false);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AutomationLaunchOutcome::Cancelled
        );
        assert!(slot.take_for(false).is_none());
    }

    #[test]
    fn a_running_recording_keeps_its_run_when_a_screenshot_is_cancelled() {
        let (_tmp, runner) = runner();
        let slot = AutomationCaptureSlot::default();
        let (rec, rx) = begin(&runner, AutomationCaptureMode::RecordingArea);
        slot.set(rec);
        slot.abandon_unless_recording_active(true);
        assert!(
            rx.try_recv().is_err(),
            "the recording's run must stay pending"
        );
        slot.abandon_recording();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AutomationLaunchOutcome::Cancelled
        );
    }

    #[test]
    fn replacing_a_stale_run_abandons_it_and_expired_runs_are_not_handed_out() {
        let (_tmp, runner) = runner();
        let slot = AutomationCaptureSlot::default();
        let (first, first_rx) = begin(&runner, AutomationCaptureMode::Area);
        slot.set(first);
        let (second, _rx) = begin(&runner, AutomationCaptureMode::Area);
        let second_routing = second.routing;
        slot.set(second);
        assert_eq!(
            first_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AutomationLaunchOutcome::Cancelled
        );
        // The run expired (e.g. the waiter timed out) before the capture finished.
        runner.abandon(second_routing);
        assert!(slot.take_for(false).is_none());
    }
}
