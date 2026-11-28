mod cli;
mod client;
mod doctor_cmd;
mod mcp;
mod measure_cmd;
mod output;
mod record_cmd;

use clap::Parser;
use clap::error::ErrorKind as ClapErrorKind;
use serde::Serialize;
use serde_json::json;
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::{
    CaptureAreaParams, CaptureScreenParams, CaptureWindowParams, CliAppList, CliAutomationList,
    CliAutomationRunParams, CliAutomationRunResult, CliAutomationRunState, CliCaptureResult,
    CliDisplayList, CliError, CliErrorCode, CliRecordingResult, CliRecordingStatus, CliStatus,
    CliWindowList, ListWindowsParams, PROTOCOL_VERSION, RecordAreaParams, RecordScreenParams,
    RecordStopParams, RecordWindowParams,
};
use std::io::IsTerminal;
use std::path::Path;
use std::time::Duration;

use crate::cli::{
    AUTOMATION_RUN_TIMEOUT_SECS, AutomationCommands, CaptureCommands, CaptureOutputArgs, Cli,
    Commands, DEFAULT_MCP_TIMEOUT_SECS, GlobalOptions, ListCommands, MeasureCommands,
    RecordCommands, subcommand_path, validation_error,
};
use crate::client::{CliSocketClient, SessionOptions, exec_daemon, parse_protocol_version};
use crate::doctor_cmd::run_doctor;
use crate::mcp::run_mcp_stdio;
use crate::measure_cmd::{MeasureCaptureTarget, execute_measure_capture, execute_measure_image};
use crate::output::{
    HumanReadable, OutputDestination, OutputMode, OutputRenderer, expand_tilde,
    move_staged_to_output, normalize_lexical_path, preflight_output, write_stderr_str,
    write_stdout_str,
};
use crate::record_cmd::{
    MINIMUM_STOP_TIMEOUT, RecordStartRequest, deliver_recording_result, execute_record_start,
};

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionInfo {
    cli_version: String,
    protocol_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_build: Option<String>,
}

impl HumanReadable for VersionInfo {
    fn human_description(&self) -> String {
        match &self.app_version {
            Some(app) => format!("snapshotty {} (Snapshotty {app})", self.cli_version),
            None => format!("snapshotty {}", self.cli_version),
        }
    }
}

fn main() {
    // Ignore SIGPIPE so early-closing pipes (e.g. `| head`) return an error
    // instead of terminating the process before cleanup.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let raw_args: Vec<String> = std::env::args().collect();
    let stdout_is_tty = std::io::stdout().is_terminal();

    let cli = match Cli::try_parse_from(&raw_args) {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion => {
                let _ = err.print();
                std::process::exit(0);
            }
            _ => {
                let json_flag = raw_args.iter().any(|a| a == "--json");
                let mode = OutputRenderer::mode(json_flag, stdout_is_tty);
                let renderer = OutputRenderer::new(mode);
                if mode == OutputMode::Human {
                    write_stderr_str(&format!("{err}"));
                } else {
                    let sub = subcommand_path(&raw_args);
                    let help_cmd = if sub.is_empty() {
                        "snapshotty --help".to_string()
                    } else {
                        format!("snapshotty help {}", sub.join(" "))
                    };
                    let cli_err = CliError::new(
                        CliErrorCode::InvalidArguments,
                        err.render().to_string().trim().to_string(),
                    )
                    .with_hint(format!("Run `{help_cmd}`"));
                    write_stderr_str(&renderer.render_error(&cli_err));
                }
                std::process::exit(CliErrorCode::InvalidArguments.exit_code());
            }
        },
    };

    let mode = OutputRenderer::mode(cli.global.json, stdout_is_tty);
    let renderer = OutputRenderer::new(mode);

    if let Err(msg) = cli.global.validate() {
        fail_with_error(&renderer, &validation_error(msg));
    }

    let exit_code = dispatch(cli, &renderer);
    std::process::exit(exit_code);
}

fn fail_with_error(renderer: &OutputRenderer, err: &CliError) -> ! {
    write_stderr_str(&renderer.render_error(err));
    std::process::exit(err.code.exit_code());
}

fn validate_or_exit(res: Result<(), String>, renderer: &OutputRenderer) {
    if let Err(msg) = res {
        fail_with_error(renderer, &validation_error(msg));
    }
}

fn session_options(global: &GlobalOptions, timeout_override: Option<f64>) -> SessionOptions {
    let req_timeout = timeout_override.unwrap_or_else(|| global.effective_timeout());
    SessionOptions::new(
        Duration::from_secs_f64(req_timeout),
        Duration::from_secs_f64(global.launch_timeout),
        !global.no_launch,
        CLI_VERSION,
    )
}

fn connect_client(
    global: &GlobalOptions,
    timeout_override: Option<f64>,
) -> Result<CliSocketClient, CliError> {
    let opts = session_options(global, timeout_override);
    CliSocketClient::open(&opts)
}

fn dispatch(cli: Cli, renderer: &OutputRenderer) -> i32 {
    match cli.command {
        Commands::Status => {
            let mut client = match connect_client(&cli.global, None) {
                Ok(c) => c,
                Err(e) => return report_err(renderer, &e),
            };
            match client.call::<_, CliStatus>("system.status", &json!({})) {
                Ok(status) => render_and_print(renderer, &status),
                Err(e) => report_err(renderer, &e),
            }
        }
        Commands::Doctor => {
            match run_doctor(
                CLI_VERSION,
                Duration::from_secs_f64(cli.global.effective_timeout()),
                Duration::from_secs_f64(cli.global.launch_timeout),
                renderer,
            ) {
                Ok(()) => 0,
                Err(code) => code,
            }
        }
        Commands::Version => {
            let mut opts = session_options(&cli.global, None);
            opts.allows_launch = false;
            let socket_path = SnapshottyPaths::resolve().cli_socket_path();
            let conn_res = CliSocketClient::open_at(&socket_path, &opts);
            let (app_version, app_build, conn_err) = match conn_res {
                Ok(client) => (
                    Some(client.hello().app_version.clone()),
                    client.hello().app_build.clone(),
                    None,
                ),
                Err(e) => (None, None, Some(e)),
            };
            let info = VersionInfo {
                cli_version: CLI_VERSION.to_string(),
                protocol_version: PROTOCOL_VERSION.to_string(),
                app_version,
                app_build,
            };
            if let Err(e) = renderer.render(&info).map(|s| write_stdout_str(&s)) {
                return report_err(renderer, &e);
            }
            if let Some(err) = conn_err {
                return report_err(renderer, &err);
            }
            0
        }
        Commands::List { command } => match command {
            ListCommands::Displays => {
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                match client.call::<_, CliDisplayList>("list.displays", &json!({})) {
                    Ok(list) => render_and_print(renderer, &list),
                    Err(e) => report_err(renderer, &e),
                }
            }
            ListCommands::Windows(args) => {
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                let params = ListWindowsParams {
                    app: args.app,
                    include_offscreen: args.all,
                };
                match client.call::<_, CliWindowList>("list.windows", &params) {
                    Ok(list) => render_and_print(renderer, &list),
                    Err(e) => report_err(renderer, &e),
                }
            }
            ListCommands::Apps => {
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                match client.call::<_, CliAppList>("list.apps", &json!({})) {
                    Ok(list) => render_and_print(renderer, &list),
                    Err(e) => report_err(renderer, &e),
                }
            }
        },
        Commands::Capture { command } => match command {
            CaptureCommands::Screen(args) => {
                let opts = match args.output.to_capture_options(true) {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                run_capture(
                    "capture.screen",
                    &CaptureScreenParams {
                        display: args.display,
                        options: opts,
                    },
                    &args.output,
                    &cli.global,
                    renderer,
                )
            }
            CaptureCommands::Window(args) => {
                let opts = match args.output.to_capture_options(!args.no_shadow) {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                let selector = match args.selection.to_selector() {
                    Ok(s) => s,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                run_capture(
                    "capture.window",
                    &CaptureWindowParams {
                        window: selector,
                        options: opts,
                    },
                    &args.output,
                    &cli.global,
                    renderer,
                )
            }
            CaptureCommands::Area(args) => {
                let opts = match args.output.to_capture_options(true) {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                run_capture(
                    "capture.area",
                    &CaptureAreaParams {
                        rect: args.rect,
                        options: opts,
                    },
                    &args.output,
                    &cli.global,
                    renderer,
                )
            }
        },
        Commands::Record { command } => match command {
            RecordCommands::Screen(args) => {
                let rec_opts = match args.output.to_recording_options() {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                let display = args.display;
                match execute_record_start(
                    RecordStartRequest {
                        method: "record.screen",
                        output_arg: args.output.output.as_deref(),
                        force: args.output.force,
                        duration_secs: args.output.duration,
                        detach: args.output.detach,
                    },
                    |output| RecordScreenParams {
                        display,
                        options: rec_opts,
                        output,
                    },
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            }
            RecordCommands::Window(args) => {
                let rec_opts = match args.output.to_recording_options() {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                let selector = match args.selection.to_selector() {
                    Ok(s) => s,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                match execute_record_start(
                    RecordStartRequest {
                        method: "record.window",
                        output_arg: args.output.output.as_deref(),
                        force: args.output.force,
                        duration_secs: args.output.duration,
                        detach: args.output.detach,
                    },
                    |output| RecordWindowParams {
                        window: selector,
                        options: rec_opts,
                        output,
                    },
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            }
            RecordCommands::Area(args) => {
                let rec_opts = match args.output.to_recording_options() {
                    Ok(o) => o,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                let rect = args.rect;
                match execute_record_start(
                    RecordStartRequest {
                        method: "record.area",
                        output_arg: args.output.output.as_deref(),
                        force: args.output.force,
                        duration_secs: args.output.duration,
                        detach: args.output.detach,
                    },
                    |output| RecordAreaParams {
                        rect,
                        options: rec_opts,
                        output,
                    },
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(code) => code,
                }
            }
            RecordCommands::Stop(args) => {
                validate_or_exit(args.validate(), renderer);
                let cwd = match std::env::current_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        return report_err(
                            renderer,
                            &CliError::new(
                                CliErrorCode::Internal,
                                format!("Could not determine current directory: {e}"),
                            ),
                        );
                    }
                };
                let override_output = args.output.as_deref().and_then(|o| {
                    OutputDestination::resolve(Some(o), &cwd).to_recording_output(args.force)
                });
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                let stop_timeout = client.request_timeout().max(MINIMUM_STOP_TIMEOUT);
                match client.call_with_timeout::<_, CliRecordingResult>(
                    "record.stop",
                    &RecordStopParams { id: args.id },
                    stop_timeout,
                ) {
                    Ok(res) => {
                        match deliver_recording_result(res, override_output.as_ref(), &cwd) {
                            Ok(delivered) => render_and_print(renderer, &delivered),
                            Err(e) => report_err(renderer, &e),
                        }
                    }
                    Err(e) => report_err(renderer, &e),
                }
            }
            RecordCommands::Status => {
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                match client.call::<_, CliRecordingStatus>("record.status", &json!({})) {
                    Ok(status) => render_and_print(renderer, &status),
                    Err(e) => report_err(renderer, &e),
                }
            }
        },
        Commands::Automation { command } => match command {
            AutomationCommands::List => {
                let mut client = match connect_client(&cli.global, None) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                if let Err(e) = check_automation_protocol(&client) {
                    return report_err(renderer, &e);
                }
                match client.call::<_, CliAutomationList>("automation.list", &json!({})) {
                    Ok(list) => render_and_print(renderer, &list),
                    Err(e) => {
                        let translated = translate_automation_error(e, &client.hello().app_version);
                        report_err(renderer, &translated)
                    }
                }
            }
            AutomationCommands::Run(args) => {
                validate_or_exit(args.validate(), renderer);
                let cwd = match std::env::current_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        return report_err(
                            renderer,
                            &CliError::new(
                                CliErrorCode::Internal,
                                format!("Could not determine current directory: {e}"),
                            ),
                        );
                    }
                };
                let resolved_files = match resolve_automation_files(&args.files, &cwd) {
                    Ok(f) => f,
                    Err(e) => return report_err(renderer, &e),
                };
                let req_timeout = cli.global.timeout.unwrap_or(AUTOMATION_RUN_TIMEOUT_SECS);
                let mut client = match connect_client(&cli.global, Some(req_timeout)) {
                    Ok(c) => c,
                    Err(e) => return report_err(renderer, &e),
                };
                if let Err(e) = check_automation_protocol(&client) {
                    return report_err(renderer, &e);
                }
                let params = CliAutomationRunParams {
                    ref_id: args.automation,
                    files: if resolved_files.is_empty() {
                        None
                    } else {
                        Some(resolved_files)
                    },
                };
                match client.call::<_, CliAutomationRunResult>("automation.run", &params) {
                    Ok(res) => {
                        let code = automation_exit_code(&res);
                        let print_res = render_and_print(renderer, &res);
                        if print_res != 0 {
                            return print_res;
                        }
                        code
                    }
                    Err(e) => {
                        let translated = translate_automation_error(e, &client.hello().app_version);
                        report_err(renderer, &translated)
                    }
                }
            }
        },
        Commands::Measure { command } => match command {
            MeasureCommands::Image(args) => {
                validate_or_exit(args.validate(), renderer);
                let req = args.measure.to_request();
                match execute_measure_image(&args.path, &req, args.scale, renderer) {
                    Ok(()) => 0,
                    Err(e) => report_err(renderer, &e),
                }
            }
            MeasureCommands::Screen(args) => {
                validate_or_exit(args.measure.validate(), renderer);
                validate_or_exit(args.keep.validate(), renderer);
                let req = args.measure.to_request();
                match execute_measure_capture(
                    MeasureCaptureTarget::Screen(args.display),
                    &req,
                    args.keep.keep.as_deref(),
                    args.keep.force,
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(e) => report_err(renderer, &e),
                }
            }
            MeasureCommands::Window(args) => {
                validate_or_exit(args.measure.validate(), renderer);
                validate_or_exit(args.keep.validate(), renderer);
                let selector = match args.selection.to_selector() {
                    Ok(s) => s,
                    Err(msg) => return report_err(renderer, &validation_error(msg)),
                };
                let req = args.measure.to_request();
                match execute_measure_capture(
                    MeasureCaptureTarget::Window(selector),
                    &req,
                    args.keep.keep.as_deref(),
                    args.keep.force,
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(e) => report_err(renderer, &e),
                }
            }
            MeasureCommands::Area(args) => {
                validate_or_exit(args.measure.validate(), renderer);
                validate_or_exit(args.keep.validate(), renderer);
                let req = args.measure.to_request();
                match execute_measure_capture(
                    MeasureCaptureTarget::Area(args.rect),
                    &req,
                    args.keep.keep.as_deref(),
                    args.keep.force,
                    || connect_client(&cli.global, None),
                    renderer,
                ) {
                    Ok(()) => 0,
                    Err(e) => report_err(renderer, &e),
                }
            }
        },
        Commands::Mcp(args) => {
            let timeout = cli.global.timeout.unwrap_or(DEFAULT_MCP_TIMEOUT_SECS);
            match run_mcp_stdio(args.session.as_deref(), timeout, CLI_VERSION) {
                Ok(()) => 0,
                Err(code) => code,
            }
        }
        Commands::Open(args) => {
            validate_or_exit(args.validate(), renderer);
            let mut client = match connect_client(&cli.global, None) {
                Ok(c) => c,
                Err(e) => return report_err(renderer, &e),
            };
            match client.call_raw_with_timeout(
                "ui.deeplink",
                json!({ "url": args.url }),
                client.request_timeout(),
            ) {
                Ok(val) => print_raw_ui_response(renderer, val, &format!("Opened {}", args.url)),
                Err(e) => report_err(renderer, &e),
            }
        }
        Commands::Trigger(args) => {
            validate_or_exit(args.validate(), renderer);
            let resolved_files = if args.files.is_empty() {
                Vec::new()
            } else {
                let cwd = match std::env::current_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        return report_err(
                            renderer,
                            &CliError::new(
                                CliErrorCode::Internal,
                                format!("Could not determine current directory: {e}"),
                            ),
                        );
                    }
                };
                match resolve_automation_files(&args.files, &cwd) {
                    Ok(f) => f,
                    Err(e) => return report_err(renderer, &e),
                }
            };
            let mut client = match connect_client(&cli.global, None) {
                Ok(c) => c,
                Err(e) => return report_err(renderer, &e),
            };
            let payload = if resolved_files.is_empty() {
                json!({ "action": args.action })
            } else {
                json!({ "action": args.action, "files": resolved_files })
            };
            match client.call_raw_with_timeout("ui.trigger", payload, client.request_timeout()) {
                Ok(val) => {
                    print_raw_ui_response(renderer, val, &format!("Triggered {}", args.action))
                }
                Err(e) => report_err(renderer, &e),
            }
        }
        Commands::Daemon => match exec_daemon() {
            Ok(()) => 0,
            Err(e) => report_err(renderer, &e),
        },
    }
}

fn print_raw_ui_response(
    renderer: &OutputRenderer,
    val: serde_json::Value,
    human_fallback: &str,
) -> i32 {
    match renderer.mode {
        OutputMode::Json { pretty } => {
            let out_val = if val.is_null() {
                json!({ "ok": true })
            } else {
                val
            };
            match OutputRenderer::json(&out_val, pretty) {
                Ok(s) => {
                    write_stdout_str(&format!("{s}\n"));
                    0
                }
                Err(e) => report_err(renderer, &e),
            }
        }
        OutputMode::Human => {
            write_stdout_str(&format!("{human_fallback}\n"));
            0
        }
    }
}

fn run_capture<P: Serialize>(
    method: &str,
    params: &P,
    output: &CaptureOutputArgs,
    global: &GlobalOptions,
    renderer: &OutputRenderer,
) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            return report_err(
                renderer,
                &CliError::new(
                    CliErrorCode::Internal,
                    format!("Could not determine current directory: {e}"),
                ),
            );
        }
    };
    let dest = OutputDestination::resolve(output.output.as_deref(), &cwd);
    if let Err(e) = preflight_output(&dest, output.force) {
        return report_err(renderer, &e);
    }

    let mut client = match connect_client(global, None) {
        Ok(c) => c,
        Err(e) => return report_err(renderer, &e),
    };

    let result: CliCaptureResult = match client.call(method, params) {
        Ok(r) => r,
        Err(e) => return report_err(renderer, &e),
    };

    let written = match move_staged_to_output(result, &dest, output.force, |bytes| {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        out.write_all(bytes).map_err(|e| {
            CliError::new(
                CliErrorCode::Internal,
                format!("Could not write the image to stdout: {e}"),
            )
        })?;
        out.flush().map_err(|e| {
            CliError::new(
                CliErrorCode::Internal,
                format!("Could not flush stdout: {e}"),
            )
        })
    }) {
        Ok(w) => w,
        Err(e) => return report_err(renderer, &e),
    };

    if dest == OutputDestination::StandardOutput {
        if global.json {
            let compact = OutputRenderer::new(OutputMode::Json { pretty: false });
            match compact.render(&written) {
                Ok(s) => write_stderr_str(&s),
                Err(e) => return report_err(renderer, &e),
            }
        }
        0
    } else {
        render_and_print(renderer, &written)
    }
}

fn render_and_print<T: Serialize + HumanReadable>(renderer: &OutputRenderer, value: &T) -> i32 {
    match renderer.render(value) {
        Ok(s) => {
            write_stdout_str(&s);
            0
        }
        Err(e) => report_err(renderer, &e),
    }
}

fn report_err(renderer: &OutputRenderer, err: &CliError) -> i32 {
    write_stderr_str(&renderer.render_error(err));
    err.code.exit_code()
}

pub fn check_automation_protocol(client: &CliSocketClient) -> Result<(), CliError> {
    if let Some(ver) = parse_protocol_version(&client.hello().protocol_version)
        && ver < (1, 1)
    {
        return Err(automation_update_error(&client.hello().app_version));
    }
    Ok(())
}

pub fn translate_automation_error(err: CliError, app_version: &str) -> CliError {
    if err.code == CliErrorCode::UnknownMethod {
        automation_update_error(app_version)
    } else {
        err
    }
}

fn automation_update_error(app_version: &str) -> CliError {
    let running = if app_version.is_empty() {
        "The running Snapshotty".to_string()
    } else {
        format!("Snapshotty {app_version}")
    };
    CliError::new(
        CliErrorCode::UnknownMethod,
        "Update Snapshotty to use automations",
    )
    .with_hint(format!(
        "{running} does not support `snapshotty automation`; update Snapshotty"
    ))
}

pub fn resolve_automation_files(
    raw_paths: &[String],
    current_dir: &Path,
) -> Result<Vec<String>, CliError> {
    let mut resolved = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let expanded = expand_tilde(raw);
        let joined = if expanded.is_absolute() {
            expanded
        } else {
            current_dir.join(expanded)
        };
        let path = normalize_lexical_path(&joined);
        let Ok(meta) = std::fs::metadata(&path) else {
            return Err(CliError::new(
                CliErrorCode::TargetNotFound,
                format!("No file at {}", path.display()),
            ));
        };
        if meta.is_dir() {
            return Err(CliError::new(
                CliErrorCode::InvalidArguments,
                format!("{} is a directory", path.display()),
            )
            .with_hint("Pass image or video files to --file"));
        }
        resolved.push(path.to_string_lossy().into_owned());
    }
    Ok(resolved)
}

pub fn automation_exit_code(result: &CliAutomationRunResult) -> i32 {
    match result.state {
        CliAutomationRunState::Cancelled => 6,
        CliAutomationRunState::Finished => {
            if result.is_error {
                CliErrorCode::Internal.exit_code()
            } else {
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn automation_helpers_and_exit_codes() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("shot.png");
        std::fs::write(&file, b"x").unwrap();

        let resolved =
            resolve_automation_files(&["shot.png".into(), "./shot.png".into()], tmp.path())
                .unwrap();
        assert_eq!(
            resolved,
            vec![
                file.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            ]
        );

        assert_eq!(
            resolve_automation_files(&["missing.png".into()], tmp.path())
                .unwrap_err()
                .code,
            CliErrorCode::TargetNotFound
        );
        assert_eq!(
            resolve_automation_files(&[".".into()], tmp.path())
                .unwrap_err()
                .code,
            CliErrorCode::InvalidArguments
        );

        let finished = CliAutomationRunResult {
            run_id: "R".into(),
            automation_id: "A".into(),
            state: CliAutomationRunState::Finished,
            files: vec![],
            link: None,
            message: "Done".into(),
            is_error: false,
            text: None,
        };
        let failed = CliAutomationRunResult {
            is_error: true,
            ..finished.clone()
        };
        let cancelled = CliAutomationRunResult {
            state: CliAutomationRunState::Cancelled,
            ..finished.clone()
        };

        assert_eq!(automation_exit_code(&finished), 0);
        assert_eq!(automation_exit_code(&failed), 1);
        assert_eq!(automation_exit_code(&cancelled), 6);

        let translated = translate_automation_error(
            CliError::new(CliErrorCode::UnknownMethod, "unsupported"),
            "0.9.0",
        );
        assert_eq!(translated.code, CliErrorCode::UnknownMethod);
        assert_eq!(translated.message, "Update Snapshotty to use automations");
    }
}
