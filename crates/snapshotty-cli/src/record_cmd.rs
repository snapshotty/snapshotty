use snapshotty_proto::{
    CliError, CliErrorCode, CliRecordingInfo, CliRecordingOutput, CliRecordingResult,
    CliRecordingStatus, RecordStopParams,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::client::CliSocketClient;
use crate::output::{
    OutputDestination, OutputMode, OutputRenderer, deliver_recording, format_duration_text,
    preflight_output, write_stderr_str, write_stdout_str,
};

pub const MINIMUM_STOP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingEndReason {
    Signal,
    Duration,
    StoppedElsewhere,
}

static GLOBAL_SIGNAL_COUNT: AtomicUsize = AtomicUsize::new(0);
static SIGNAL_HANDLERS_ACTIVE: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    let prev = GLOBAL_SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst);
    if prev >= 1 {
        unsafe {
            libc::_exit(130);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    local_count: Arc<AtomicUsize>,
    use_global: bool,
}

impl StopSignal {
    pub fn new_local() -> Self {
        Self {
            local_count: Arc::new(AtomicUsize::new(0)),
            use_global: false,
        }
    }

    pub fn install_global() -> Self {
        GLOBAL_SIGNAL_COUNT.store(0, Ordering::SeqCst);
        SIGNAL_HANDLERS_ACTIVE.store(true, Ordering::SeqCst);
        unsafe {
            let handler = handle_stop_signal as *const () as libc::sighandler_t;
            libc::signal(libc::SIGINT, handler);
            libc::signal(libc::SIGTERM, handler);
            libc::signal(libc::SIGHUP, handler);
        }
        Self {
            local_count: Arc::new(AtomicUsize::new(0)),
            use_global: true,
        }
    }

    pub fn uninstall(&self) {
        if self.use_global && SIGNAL_HANDLERS_ACTIVE.swap(false, Ordering::SeqCst) {
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
            }
        }
    }

    pub fn is_requested(&self) -> bool {
        if self.use_global {
            GLOBAL_SIGNAL_COUNT.load(Ordering::SeqCst) > 0
        } else {
            self.local_count.load(Ordering::SeqCst) > 0
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn request_local(&self) -> usize {
        self.local_count.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl Drop for StopSignal {
    fn drop(&mut self) {
        self.uninstall();
    }
}

pub struct RecordingWaiter<N, S, F> {
    pub id: String,
    pub duration: Option<Duration>,
    pub stop_signal: StopSignal,
    pub poll_interval: Duration,
    pub tick: Duration,
    pub now: N,
    pub sleep: S,
    pub status: F,
}

impl<N, S, F> RecordingWaiter<N, S, F>
where
    N: FnMut() -> Instant,
    S: FnMut(Duration),
    F: FnMut() -> Result<CliRecordingStatus, CliError>,
{
    pub fn new(
        id: impl Into<String>,
        duration: Option<Duration>,
        stop_signal: StopSignal,
        now: N,
        sleep: S,
        status: F,
    ) -> Self {
        Self {
            id: id.into(),
            duration,
            stop_signal,
            poll_interval: Duration::from_secs(1),
            tick: Duration::from_millis(50),
            now,
            sleep,
            status,
        }
    }

    pub fn wait(&mut self) -> Result<RecordingEndReason, CliError> {
        let start = (self.now)();
        let mut last_poll = start;
        loop {
            if self.stop_signal.is_requested() {
                return Ok(RecordingEndReason::Signal);
            }
            let current = (self.now)();
            if let Some(dur) = self.duration
                && current.saturating_duration_since(start) >= dur
            {
                return Ok(RecordingEndReason::Duration);
            }
            if current.saturating_duration_since(last_poll) >= self.poll_interval {
                last_poll = current;
                let st = (self.status)()?;
                let active_id = st.recording.as_ref().map(|r| r.id.as_str());
                if active_id != Some(self.id.as_str()) {
                    return Ok(RecordingEndReason::StoppedElsewhere);
                }
            }
            (self.sleep)(self.tick);
        }
    }
}

pub fn deliver_recording_result(
    mut result: CliRecordingResult,
    override_output: Option<&CliRecordingOutput>,
    current_dir: &std::path::Path,
) -> Result<CliRecordingResult, CliError> {
    let chosen = override_output.or(result.output.as_ref());
    let (dest, force) = match chosen {
        Some(out) => (
            OutputDestination::resolve(Some(&out.path), current_dir),
            out.force,
        ),
        None => (OutputDestination::Staging, false),
    };
    result.file.path = deliver_recording(&result.file.path, &dest, force)?;
    result.output = None;
    Ok(result)
}

pub struct RecordStartRequest<'a> {
    pub method: &'a str,
    pub output_arg: Option<&'a str>,
    pub force: bool,
    pub duration_secs: Option<f64>,
    pub detach: bool,
}

pub fn execute_record_start<P: serde::Serialize>(
    req: RecordStartRequest<'_>,
    build_params: impl FnOnce(Option<CliRecordingOutput>) -> P,
    client_fn: impl FnOnce() -> Result<CliSocketClient, CliError>,
    renderer: &OutputRenderer,
) -> Result<(), i32> {
    let RecordStartRequest {
        method,
        output_arg,
        force,
        duration_secs,
        detach,
    } = req;
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            let err = CliError::new(
                CliErrorCode::Internal,
                format!("Could not determine current directory: {e}"),
            );
            write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };

    let dest = OutputDestination::resolve(output_arg, &cwd);
    if let Err(err) = preflight_output(&dest, force) {
        write_stderr_str(&renderer.render_error(&err));
        return Err(err.code.exit_code());
    }

    let params = build_params(dest.to_recording_output(force));

    let stop_signal = if !detach {
        StopSignal::install_global()
    } else {
        StopSignal::new_local()
    };

    let mut client = match client_fn() {
        Ok(c) => c,
        Err(err) => {
            write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };

    let info: CliRecordingInfo = match client.call(method, &params) {
        Ok(i) => i,
        Err(err) => {
            write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };

    if detach {
        match renderer.render(&info) {
            Ok(text) => write_stdout_str(&text),
            Err(err) => {
                write_stderr_str(&renderer.render_error(&err));
                return Err(err.code.exit_code());
            }
        }
        if renderer.mode == OutputMode::Human {
            write_stderr_str("Stop it with `snapshotty record stop`.\n");
        }
        return Ok(());
    }

    if renderer.mode == OutputMode::Human {
        let until = duration_secs
            .map(|d| format!("for {} or ", format_duration_text(d)))
            .unwrap_or_default();
        write_stderr_str(&format!("Recording {} {until}until Ctrl-C…\n", info.id));
    }

    let rec_id = info.id.clone();
    let duration = duration_secs.map(Duration::from_secs_f64);
    let wait_res = {
        let mut waiter = RecordingWaiter::new(
            rec_id.clone(),
            duration,
            stop_signal,
            Instant::now,
            std::thread::sleep,
            || client.call("record.status", &serde_json::json!({})),
        );
        waiter.wait()
    };

    let reason = match wait_res {
        Ok(r) => r,
        Err(err) => {
            write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };

    let stop_timeout = client.request_timeout().max(MINIMUM_STOP_TIMEOUT);
    let result: CliRecordingResult = match client.call_with_timeout(
        "record.stop",
        &RecordStopParams {
            id: Some(rec_id.clone()),
        },
        stop_timeout,
    ) {
        Ok(r) => r,
        Err(err)
            if err.code == CliErrorCode::TargetNotFound
                && reason == RecordingEndReason::StoppedElsewhere =>
        {
            if renderer.mode == OutputMode::Human {
                write_stderr_str(&format!(
                    "Recording {rec_id} was stopped and saved by another snapshotty command.\n"
                ));
            } else {
                write_stderr_str(
                    &renderer
                        .render_error(&CliError::new(CliErrorCode::TargetNotFound, err.message)),
                );
            }
            return Err(CliErrorCode::TargetNotFound.exit_code());
        }
        Err(err) => {
            write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };

    match deliver_recording_result(result, None, &cwd).and_then(|r| renderer.render(&r)) {
        Ok(text) => {
            write_stdout_str(&text);
            Ok(())
        }
        Err(err) => {
            write_stderr_str(&renderer.render_error(&err));
            Err(err.code.exit_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_proto::{CliRecordingState, CliRect, CliVideoFormat};

    fn running_status() -> CliRecordingStatus {
        CliRecordingStatus {
            recording: Some(CliRecordingInfo {
                id: "rec".into(),
                state: CliRecordingState::Recording,
                format: CliVideoFormat::Mov,
                rect: CliRect::new(0.0, 0.0, 100.0, 100.0),
                display_id: Some(1),
                window: None,
                matched_candidates: None,
                elapsed_seconds: 1,
                output: None,
            }),
            interactive_recording_active: false,
        }
    }

    #[test]
    fn recording_waiter_stops_on_duration_signal_and_external_stop() {
        use std::cell::Cell;

        let base = Instant::now();

        // Duration
        let clock = Cell::new(base);
        let mut polls = 0;
        let mut waiter = RecordingWaiter::new(
            "rec",
            Some(Duration::from_secs(3)),
            StopSignal::new_local(),
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || {
                polls += 1;
                Ok(running_status())
            },
        );
        assert_eq!(waiter.wait().unwrap(), RecordingEndReason::Duration);
        assert_eq!(polls, 2);

        // Signal
        let clock2 = Cell::new(base);
        let sig = StopSignal::new_local();
        let sig_clone = sig.clone();
        let mut ticks = 0;
        let mut waiter2 = RecordingWaiter::new(
            "rec",
            None,
            sig,
            || clock2.get(),
            |d| {
                clock2.set(clock2.get() + d);
                ticks += 1;
                if ticks == 5 {
                    sig_clone.request_local();
                }
            },
            || Ok(running_status()),
        );
        assert_eq!(waiter2.wait().unwrap(), RecordingEndReason::Signal);

        // Stopped elsewhere
        let clock3 = Cell::new(base);
        let mut polls3 = 0;
        let mut waiter3 = RecordingWaiter::new(
            "rec",
            None,
            StopSignal::new_local(),
            || clock3.get(),
            |d| clock3.set(clock3.get() + d),
            || {
                polls3 += 1;
                if polls3 < 3 {
                    Ok(running_status())
                } else {
                    Ok(CliRecordingStatus {
                        recording: None,
                        interactive_recording_active: false,
                    })
                }
            },
        );
        assert_eq!(
            waiter3.wait().unwrap(),
            RecordingEndReason::StoppedElsewhere
        );
        assert_eq!(polls3, 3);
    }
}
