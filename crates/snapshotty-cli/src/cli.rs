use clap::{Args, Parser, Subcommand, ValueEnum};
use regex::Regex;
use snapshotty_measure::{MeasureAxis, MeasureEdgeScanner};
use snapshotty_proto::{
    AppWindowQuery, CaptureOptions, CliError, CliErrorCode, CliImageFormat, CliRect,
    CliVideoFormat, CliVideoQuality, DisplayNamedSelector, DisplaySelector, RecordingOptions,
    WindowSelector,
};
use std::path::Path;

use crate::measure_cmd::{MeasurePoint, MeasureRequest};
use crate::output::expand_tilde;

pub const DEFAULT_TIMEOUT_SECS: f64 = 30.0;
pub const AUTOMATION_RUN_TIMEOUT_SECS: f64 = 300.0;
pub const DEFAULT_LAUNCH_TIMEOUT_SECS: f64 = 15.0;
pub const DEFAULT_MCP_TIMEOUT_SECS: f64 = 90.0;

#[derive(Debug, Parser)]
#[command(
    name = "snapshotty",
    version,
    about = "Capture and record the screen and run automations with Snapshotty from the command line.",
    long_about = "Capture and record the screen and run automations with Snapshotty from the command line.\n\n\
        Output is JSON when stdout is not a terminal, or with --json.\n\n\
        Exit codes:\n  \
          0  success\n  \
          1  internal error, or an automation step failed\n  \
          2  invalid arguments\n  \
          3  no capture backend (desktop portal or GNOME extension) or Snapshotty onboarding missing\n  \
          4  display, window, area, file, recording or automation not found\n  \
          5  Snapshotty unavailable, busy, disabled, or version mismatch\n  \
          6  the automation's capture was cancelled\n  \
          7  this app (or this automation) is not allowed to use Snapshotty"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalOptions,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Clone, Args)]
pub struct GlobalOptions {
    /// Print JSON even when stdout is a terminal.
    #[arg(long, global = true)]
    pub json: bool,

    /// Seconds to wait for each Snapshotty request (default 30; `automation run`: 300; `mcp`: 90).
    #[arg(long = "timeout", global = true, value_name = "S")]
    pub timeout: Option<f64>,

    /// Seconds to wait for Snapshotty to start.
    #[arg(long = "launch-timeout", global = true, default_value_t = DEFAULT_LAUNCH_TIMEOUT_SECS, value_name = "S")]
    pub launch_timeout: f64,

    /// Fail instead of starting Snapshotty when it is not running.
    #[arg(long = "no-launch", global = true)]
    pub no_launch: bool,
}

impl GlobalOptions {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(t) = self.timeout
            && (!t.is_finite() || t <= 0.0)
        {
            return Err("--timeout must be greater than 0.".to_string());
        }
        if !self.launch_timeout.is_finite() || self.launch_timeout <= 0.0 {
            return Err("--launch-timeout must be greater than 0.".to_string());
        }
        Ok(())
    }

    pub fn effective_timeout(&self) -> f64 {
        self.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS)
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Show whether Snapshotty can capture for this app.
    Status,
    /// Check that snapshotty can reach Snapshotty and capture.
    Doctor,
    /// Show the CLI and Snapshotty versions.
    Version,
    /// List displays, windows or apps.
    List {
        #[command(subcommand)]
        command: ListCommands,
    },
    /// Capture a display, a window or an area without user interaction.
    Capture {
        #[command(subcommand)]
        command: CaptureCommands,
    },
    /// Record a display, a window or an area to a video file.
    Record {
        #[command(subcommand)]
        command: RecordCommands,
    },
    /// List and run Snapshotty automations.
    Automation {
        #[command(subcommand)]
        command: AutomationCommands,
    },
    /// Measure UI elements in an image or a fresh capture.
    Measure {
        #[command(subcommand)]
        command: MeasureCommands,
    },
    /// Serve Annotate's AI tools over MCP (stdio) for an agent Snapshotty started.
    #[command(hide = true)]
    Mcp(McpArgs),
    /// Open a snapshotty:// deep link URL in the running Snapshotty daemon.
    Open(OpenArgs),
    /// Trigger a Snapshotty action (for desktop/WM hotkeys, e.g. capture-area).
    Trigger(TriggerArgs),
    /// Exec the sibling snapshotty-app binary with --daemon.
    Daemon,
}

#[derive(Debug, Subcommand)]
pub enum ListCommands {
    /// List connected displays.
    Displays,
    /// List windows, front to back.
    Windows(ListWindowsArgs),
    /// List running apps that have windows.
    Apps,
}

#[derive(Debug, Args)]
pub struct ListWindowsArgs {
    /// Only windows of this app (name or bundle ID).
    #[arg(long)]
    pub app: Option<String>,
    /// Include windows that are not on screen.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Subcommand)]
pub enum CaptureCommands {
    /// Capture a whole display, or every display.
    Screen(CaptureScreenArgs),
    /// Capture one window, even when other windows cover it.
    Window(CaptureWindowArgs),
    /// Capture a rectangle of the screen.
    Area(CaptureAreaArgs),
}

#[derive(Debug, Args)]
pub struct CaptureScreenArgs {
    #[command(flatten)]
    pub output: CaptureOutputArgs,
    /// main, all, or a display ID from `snapshotty list displays`.
    #[arg(long, default_value = "main", value_parser = parse_display_selector)]
    pub display: DisplaySelector,
}

#[derive(Debug, Args)]
pub struct CaptureWindowArgs {
    #[command(flatten)]
    pub output: CaptureOutputArgs,
    #[command(flatten)]
    pub selection: WindowSelectionArgs,
    /// Capture without the window shadow.
    #[arg(long = "no-shadow")]
    pub no_shadow: bool,
}

#[derive(Debug, Args)]
pub struct CaptureAreaArgs {
    #[command(flatten)]
    pub output: CaptureOutputArgs,
    /// Rectangle as x,y,width,height in points.
    #[arg(long, allow_hyphen_values = true, value_name = "X,Y,W,H", value_parser = parse_rect)]
    pub rect: CliRect,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ImageFormatArg {
    Png,
    Jpg,
    Jpeg,
    Webp,
    Heic,
    Heif,
    Avif,
}

impl From<ImageFormatArg> for CliImageFormat {
    fn from(value: ImageFormatArg) -> Self {
        match value {
            ImageFormatArg::Png => CliImageFormat::Png,
            ImageFormatArg::Jpg | ImageFormatArg::Jpeg => CliImageFormat::Jpeg,
            ImageFormatArg::Webp => CliImageFormat::Webp,
            ImageFormatArg::Heic | ImageFormatArg::Heif => CliImageFormat::Heic,
            ImageFormatArg::Avif => CliImageFormat::Avif,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct CaptureOutputArgs {
    /// Where to write the capture: a file, a directory (trailing /), or - for stdout.
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<String>,
    /// Image format. Defaults to the --output extension, else png.
    #[arg(long)]
    pub format: Option<ImageFormatArg>,
    /// JPEG, HEIC or AVIF quality, 0 to 1.
    #[arg(long)]
    pub quality: Option<f64>,
    /// Downscale so the longest edge is at most this many pixels.
    #[arg(long = "max-dimension", value_name = "PX")]
    pub max_dimension: Option<u32>,
    /// Include the mouse cursor.
    #[arg(long)]
    pub cursor: bool,
    /// Overwrite existing files at --output.
    #[arg(long)]
    pub force: bool,
}

impl CaptureOutputArgs {
    pub fn resolved_format(&self) -> Result<CliImageFormat, String> {
        let explicit = self.format.map(CliImageFormat::from);
        let output_ext = self
            .output
            .as_deref()
            .filter(|s| *s != "-" && !s.ends_with('/'))
            .and_then(|s| Path::new(s).extension().and_then(|e| e.to_str()))
            .and_then(CliImageFormat::from_extension);

        match (explicit, output_ext) {
            (Some(fmt), Some(ext)) if fmt != ext => Err(format!(
                "--format {} does not match the --output extension .{}.",
                fmt.file_extension(),
                ext.file_extension()
            )),
            (Some(fmt), _) => Ok(fmt),
            (None, Some(ext)) => Ok(ext),
            (None, None) => Ok(CliImageFormat::Png),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let format = self.resolved_format()?;
        if let Some(q) = self.quality {
            if !q.is_finite() || !(0.0..=1.0).contains(&q) {
                return Err("--quality must be between 0 and 1.".to_string());
            }
            if !format.accepts_quality() {
                return Err("--quality only applies to jpg, heic and avif output.".to_string());
            }
        }
        if let Some(max_dim) = self.max_dimension
            && max_dim == 0
        {
            return Err("--max-dimension must be greater than 0.".to_string());
        }
        Ok(())
    }

    pub fn to_capture_options(&self, window_shadow: bool) -> Result<CaptureOptions, String> {
        self.validate()?;
        Ok(CaptureOptions {
            format: self.resolved_format()?,
            quality: self.quality,
            max_dimension: self.max_dimension,
            show_cursor: self.cursor,
            window_shadow,
        })
    }
}

#[derive(Debug, Clone, Args)]
pub struct WindowSelectionArgs {
    /// Window ID from `snapshotty list windows`.
    #[arg(long)]
    pub id: Option<u32>,
    /// App name or bundle ID.
    #[arg(long)]
    pub app: Option<String>,
    /// Regular expression matched against window titles (with --app).
    #[arg(long, value_name = "REGEX")]
    pub title: Option<String>,
    /// 0-based index among matching windows, front to back (with --app).
    #[arg(long, allow_hyphen_values = true, value_name = "N")]
    pub index: Option<i64>,
    /// The focused window of the frontmost app.
    #[arg(long)]
    pub active: bool,
}

impl WindowSelectionArgs {
    pub fn to_selector(&self) -> Result<WindowSelector, String> {
        match (self.id, self.app.as_deref(), self.active) {
            (Some(id), None, false) => {
                if self.title.is_some() || self.index.is_some() {
                    return Err("--title and --index only apply with --app.".to_string());
                }
                Ok(WindowSelector::Id { id })
            }
            (None, Some(app), false) => {
                if let Some(pattern) = &self.title
                    && let Err(err) = Regex::new(pattern)
                {
                    return Err(format!("--title is not a valid regular expression: {err}"));
                }
                let index = match self.index {
                    Some(i) if i < 0 => return Err("--index must be 0 or greater.".to_string()),
                    Some(i) => Some(i as usize),
                    None => None,
                };
                Ok(WindowSelector::App(AppWindowQuery {
                    app: app.to_string(),
                    title_pattern: self.title.clone(),
                    index,
                }))
            }
            (None, None, true) => {
                if self.title.is_some() || self.index.is_some() {
                    return Err("--title and --index only apply with --app.".to_string());
                }
                Ok(WindowSelector::Active { active: true })
            }
            _ => Err("Pass exactly one of --id, --app or --active.".to_string()),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum RecordCommands {
    /// Record a whole display.
    Screen(RecordScreenArgs),
    /// Record one window, even when other windows cover it.
    Window(RecordWindowArgs),
    /// Record a rectangle of the screen.
    Area(RecordAreaArgs),
    /// Stop the snapshotty recording and print its file.
    Stop(RecordStopArgs),
    /// Show the snapshotty recording in progress, if any.
    Status,
}

#[derive(Debug, Args)]
pub struct RecordScreenArgs {
    #[command(flatten)]
    pub output: RecordOutputArgs,
    /// main or a display ID from `snapshotty list displays`.
    #[arg(long, default_value = "main", value_parser = parse_single_display_selector)]
    pub display: DisplaySelector,
}

#[derive(Debug, Args)]
pub struct RecordWindowArgs {
    #[command(flatten)]
    pub output: RecordOutputArgs,
    #[command(flatten)]
    pub selection: WindowSelectionArgs,
}

#[derive(Debug, Args)]
pub struct RecordAreaArgs {
    #[command(flatten)]
    pub output: RecordOutputArgs,
    /// Rectangle as x,y,width,height in points.
    #[arg(long, allow_hyphen_values = true, value_name = "X,Y,W,H", value_parser = parse_rect)]
    pub rect: CliRect,
}

#[derive(Debug, Args)]
pub struct RecordStopArgs {
    /// Recording ID from `snapshotty record status`; defaults to the current one.
    #[arg(long)]
    pub id: Option<String>,
    /// Where to write the video instead of the start command's --output.
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<String>,
    /// Overwrite an existing file at --output.
    #[arg(long)]
    pub force: bool,
}

impl RecordStopArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.output.as_deref() == Some("-") {
            return Err(
                "Recordings cannot be written to stdout; pass a file or directory to --output."
                    .to_string(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum VideoFormatArg {
    Mov,
    Mp4,
}

impl From<VideoFormatArg> for CliVideoFormat {
    fn from(value: VideoFormatArg) -> Self {
        match value {
            VideoFormatArg::Mov => CliVideoFormat::Mov,
            VideoFormatArg::Mp4 => CliVideoFormat::Mp4,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum VideoQualityArg {
    High,
    Medium,
    Low,
}

impl From<VideoQualityArg> for CliVideoQuality {
    fn from(value: VideoQualityArg) -> Self {
        match value {
            VideoQualityArg::High => CliVideoQuality::High,
            VideoQualityArg::Medium => CliVideoQuality::Medium,
            VideoQualityArg::Low => CliVideoQuality::Low,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct RecordOutputArgs {
    /// Where to write the video: a .mov/.mp4 file, or a directory (trailing /).
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<String>,
    /// Overwrite an existing file at --output.
    #[arg(long)]
    pub force: bool,
    /// Video format. Defaults to the --output extension, else mov.
    #[arg(long)]
    pub format: Option<VideoFormatArg>,
    /// Video quality: high, medium or low.
    #[arg(long, default_value = "high")]
    pub quality: VideoQualityArg,
    /// Frames per second: 30 or 60.
    #[arg(long, default_value_t = 30)]
    pub fps: u32,
    /// Leave the mouse cursor out of the video.
    #[arg(long = "no-cursor")]
    pub no_cursor: bool,
    /// Record system audio output.
    #[arg(long = "system-audio")]
    pub system_audio: bool,
    /// Record the default microphone.
    #[arg(long = "mic")]
    pub microphone: bool,
    /// Stop after this many seconds.
    #[arg(long, value_name = "S")]
    pub duration: Option<f64>,
    /// Return once recording starts; stop it with `snapshotty record stop`.
    #[arg(long)]
    pub detach: bool,
}

impl RecordOutputArgs {
    pub fn resolved_format(&self) -> Result<CliVideoFormat, String> {
        let explicit = self.format.map(CliVideoFormat::from);
        let Some(output) = self.output.as_deref() else {
            return Ok(explicit.unwrap_or(CliVideoFormat::Mov));
        };
        if output == "-" {
            return Err(
                "Recordings cannot be written to stdout; pass a file or directory to --output."
                    .to_string(),
            );
        }
        let expanded = expand_tilde(output);
        if output.ends_with('/') || (expanded.exists() && expanded.is_dir()) {
            return Ok(explicit.unwrap_or(CliVideoFormat::Mov));
        }

        let ext = Path::new(output)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if ext.is_empty() {
            return Err(
                "--output needs a .mov or .mp4 extension, or a trailing / for a directory."
                    .to_string(),
            );
        }
        let Some(output_fmt) = CliVideoFormat::from_extension(ext) else {
            return Err(format!(
                "--output extension .{ext} is not a video format; use .mov or .mp4."
            ));
        };
        if let Some(fmt) = explicit
            && fmt != output_fmt
        {
            return Err(format!(
                "--format {} does not match the --output extension .{}.",
                fmt.file_extension(),
                output_fmt.file_extension()
            ));
        }
        Ok(output_fmt)
    }

    pub fn validate(&self) -> Result<(), String> {
        let _ = self.resolved_format()?;
        if self.fps != 30 && self.fps != 60 {
            return Err("--fps must be 30 or 60.".to_string());
        }
        if let Some(dur) = self.duration {
            if !dur.is_finite() || dur <= 0.0 {
                return Err("--duration must be greater than 0.".to_string());
            }
            if self.detach {
                return Err(
                    "--duration needs the command to stay attached; drop --detach.".to_string(),
                );
            }
        }
        Ok(())
    }

    pub fn to_recording_options(&self) -> Result<RecordingOptions, String> {
        self.validate()?;
        Ok(RecordingOptions {
            format: self.resolved_format()?,
            quality: self.quality.into(),
            fps: self.fps,
            show_cursor: !self.no_cursor,
            system_audio: self.system_audio,
            microphone: self.microphone,
        })
    }
}

#[derive(Debug, Subcommand)]
pub enum AutomationCommands {
    /// List automations; the ones `automation run` can start come first.
    List,
    /// Run an automation and wait for it to finish.
    Run(AutomationRunArgs),
}

#[derive(Debug, Args)]
pub struct AutomationRunArgs {
    /// Automation id, or its name (case-insensitive).
    #[arg(value_name = "REF")]
    pub automation: String,
    /// Run on this image or video instead of capturing. Repeatable.
    #[arg(long = "file", value_name = "PATH")]
    pub files: Vec<String>,
}

impl AutomationRunArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.automation.trim().is_empty() {
            return Err("Pass an automation id or name.".to_string());
        }
        if self.files.iter().any(|f| f.is_empty()) {
            return Err("--file needs a path.".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Subcommand)]
pub enum MeasureCommands {
    /// Measure an image file. Works without Snapshotty running.
    Image(MeasureImageArgs),
    /// Capture one display and measure it.
    Screen(MeasureScreenArgs),
    /// Capture one window (without its shadow) and measure it.
    Window(MeasureWindowArgs),
    /// Capture a rectangle of the screen and measure it.
    Area(MeasureAreaArgs),
}

#[derive(Debug, Args)]
pub struct MeasureImageArgs {
    /// The image file.
    pub path: String,
    #[command(flatten)]
    pub measure: MeasureOptionsArgs,
    /// Pixels per point, instead of the scale from the image's DPI.
    #[arg(long, value_name = "S")]
    pub scale: Option<f64>,
}

impl MeasureImageArgs {
    pub fn validate(&self) -> Result<(), String> {
        self.measure.validate()?;
        if let Some(s) = self.scale
            && (!s.is_finite() || s <= 0.0)
        {
            return Err("--scale must be greater than 0.".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
pub struct MeasureScreenArgs {
    /// main or a display ID from `snapshotty list displays`.
    #[arg(long, default_value = "main", value_parser = parse_single_display_selector)]
    pub display: DisplaySelector,
    #[command(flatten)]
    pub measure: MeasureOptionsArgs,
    #[command(flatten)]
    pub keep: MeasureKeepArgs,
}

#[derive(Debug, Args)]
pub struct MeasureWindowArgs {
    #[command(flatten)]
    pub selection: WindowSelectionArgs,
    #[command(flatten)]
    pub measure: MeasureOptionsArgs,
    #[command(flatten)]
    pub keep: MeasureKeepArgs,
}

#[derive(Debug, Args)]
pub struct MeasureAreaArgs {
    /// Rectangle as x,y,width,height in points.
    #[arg(long, allow_hyphen_values = true, value_name = "X,Y,W,H", value_parser = parse_rect)]
    pub rect: CliRect,
    #[command(flatten)]
    pub measure: MeasureOptionsArgs,
    #[command(flatten)]
    pub keep: MeasureKeepArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MeasureAxisArg {
    Both,
    Horizontal,
    Vertical,
}

impl From<MeasureAxisArg> for MeasureAxis {
    fn from(value: MeasureAxisArg) -> Self {
        match value {
            MeasureAxisArg::Both => MeasureAxis::Both,
            MeasureAxisArg::Horizontal => MeasureAxis::Horizontal,
            MeasureAxisArg::Vertical => MeasureAxis::Vertical,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct MeasureOptionsArgs {
    /// Measure the run of matching pixels around x,y. Repeatable.
    #[arg(long = "at", allow_hyphen_values = true, value_name = "X,Y", value_parser = MeasurePoint::parse)]
    pub points: Vec<MeasurePoint>,
    /// Measure the content inside x,y,width,height, snapped to its edges. Repeatable.
    #[arg(long = "box", allow_hyphen_values = true, value_name = "X,Y,W,H", value_parser = parse_rect)]
    pub boxes: Vec<CliRect>,
    /// Directions --at measures.
    #[arg(long, default_value = "both")]
    pub axis: MeasureAxisArg,
    /// Largest color step (0-64) that is not an edge.
    #[arg(long, allow_hyphen_values = true, default_value_t = MeasureEdgeScanner::DEFAULT_TOLERANCE)]
    pub tolerance: i32,
    /// Report --box as given instead of snapping it to content.
    #[arg(long = "no-snap")]
    pub no_snap: bool,
    /// Coordinates are image pixels instead of points.
    #[arg(long)]
    pub pixels: bool,
}

impl MeasureOptionsArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.points.is_empty() && self.boxes.is_empty() {
            return Err("Pass at least one --at or --box.".to_string());
        }
        if !MeasureEdgeScanner::TOLERANCE_RANGE.contains(&self.tolerance) {
            return Err(format!(
                "--tolerance must be between {} and {}.",
                MeasureEdgeScanner::TOLERANCE_RANGE.start(),
                MeasureEdgeScanner::TOLERANCE_RANGE.end()
            ));
        }
        Ok(())
    }

    pub fn to_request(&self) -> MeasureRequest {
        MeasureRequest {
            points: self.points.clone(),
            boxes: self.boxes.clone(),
            axis: self.axis.into(),
            tolerance: self.tolerance,
            snap: !self.no_snap,
            inputs_are_pixels: self.pixels,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct MeasureKeepArgs {
    /// Also keep the captured PNG: a file, or a directory (trailing /).
    #[arg(long, value_name = "PATH")]
    pub keep: Option<String>,
    /// Overwrite an existing file at --keep.
    #[arg(long)]
    pub force: bool,
}

impl MeasureKeepArgs {
    pub fn validate(&self) -> Result<(), String> {
        let Some(keep) = self.keep.as_deref() else {
            return Ok(());
        };
        if keep.is_empty() || keep == "-" {
            return Err("--keep needs a file or directory path.".to_string());
        }
        if !keep.ends_with('/') {
            let ext = Path::new(keep)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !ext.is_empty() && ext != "png" {
                return Err(
                    "--keep saves a PNG; use a .png name or a directory (trailing /).".to_string(),
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
pub struct McpArgs {
    /// Session token; defaults to $SNAPSHOTTY_AGENT_SESSION.
    #[arg(long, value_name = "TOKEN")]
    pub session: Option<String>,
}

#[derive(Debug, Args)]
pub struct OpenArgs {
    /// Deep link URL (e.g. snapshotty://capture-area).
    pub url: String,
}

impl OpenArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.url.trim().is_empty() {
            return Err("Pass a non-empty URL to open.".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
pub struct TriggerArgs {
    /// Action name (e.g. capture-area, capture-fullscreen, record-screen, file-picker).
    pub action: String,
    /// File path(s) to pass to file-aware actions such as `file-picker`. Repeatable.
    #[arg(long = "file", value_name = "PATH")]
    pub files: Vec<String>,
}

impl TriggerArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.action.trim().is_empty() {
            return Err("Pass a non-empty action name to trigger.".to_string());
        }
        if self.files.iter().any(|f| f.is_empty()) {
            return Err("--file needs a path.".to_string());
        }
        Ok(())
    }
}

pub fn parse_display_selector(s: &str) -> Result<DisplaySelector, String> {
    DisplaySelector::parse_arg(s).ok_or_else(|| {
        format!("invalid display selector '{s}': expected main, all, or a numeric ID")
    })
}

pub fn parse_single_display_selector(s: &str) -> Result<DisplaySelector, String> {
    match DisplaySelector::parse_arg(s) {
        Some(DisplaySelector::Named(DisplayNamedSelector::All)) => {
            Err("--display all is not supported here; pass main or a display ID.".to_string())
        }
        Some(sel) => Ok(sel),
        None => Err(format!(
            "invalid display selector '{s}': expected main or a numeric ID"
        )),
    }
}

pub fn parse_rect(s: &str) -> Result<CliRect, String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 {
        return Err(format!("expected x,y,width,height, got '{s}'"));
    }
    let x = parts[0]
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid x in '{s}'"))?;
    let y = parts[1]
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid y in '{s}'"))?;
    let w = parts[2]
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid width in '{s}'"))?;
    let h = parts[3]
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid height in '{s}'"))?;
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
        return Err(format!(
            "rectangle '{s}' must have finite coordinates and positive width and height"
        ));
    }
    Ok(CliRect::new(x, y, w, h))
}

pub fn validation_error(message: impl Into<String>) -> CliError {
    CliError::new(CliErrorCode::InvalidArguments, message)
}

pub fn subcommand_path(args: &[String]) -> Vec<String> {
    let mut path = Vec::new();
    let mut iter = args.iter().skip(1); // skip argv[0]
    if let Some(first) = iter.next() {
        let known_top = [
            "status",
            "doctor",
            "version",
            "list",
            "capture",
            "record",
            "automation",
            "measure",
            "mcp",
            "open",
            "trigger",
            "daemon",
        ];
        if known_top.contains(&first.as_str()) {
            path.push(first.clone());
            if let Some(second) = iter.next() {
                let valid_sub = match first.as_str() {
                    "list" => ["displays", "windows", "apps"].contains(&second.as_str()),
                    "capture" => ["screen", "window", "area"].contains(&second.as_str()),
                    "record" => {
                        ["screen", "window", "area", "stop", "status"].contains(&second.as_str())
                    }
                    "automation" => ["list", "run"].contains(&second.as_str()),
                    "measure" => ["image", "screen", "window", "area"].contains(&second.as_str()),
                    _ => false,
                };
                if valid_sub {
                    path.push(second.clone());
                }
            }
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["snapshotty"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
    }

    #[test]
    fn parses_negative_rect_without_equals() {
        let cli = parse(&["capture", "area", "--rect", "-1440,0,800,600"]).unwrap();
        match cli.command {
            Commands::Capture {
                command: CaptureCommands::Area(args),
            } => {
                assert_eq!(args.rect, CliRect::new(-1440.0, 0.0, 800.0, 600.0));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let eq = parse(&["capture", "area", "--rect=-1440,-900,10,10"]).unwrap();
        match eq.command {
            Commands::Capture {
                command: CaptureCommands::Area(args),
            } => {
                assert_eq!(args.rect, CliRect::new(-1440.0, -900.0, 10.0, 10.0));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_window_selectors_and_validates() {
        let by_app = parse(&[
            "capture",
            "window",
            "--app",
            "Code",
            "--title",
            "^Docs",
            "--index",
            "1",
            "--no-shadow",
        ])
        .unwrap();
        match by_app.command {
            Commands::Capture {
                command: CaptureCommands::Window(args),
            } => {
                assert!(args.no_shadow);
                assert_eq!(
                    args.selection.to_selector().unwrap(),
                    WindowSelector::App(AppWindowQuery {
                        app: "Code".into(),
                        title_pattern: Some("^Docs".into()),
                        index: Some(1),
                    })
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        let by_id = parse(&["capture", "window", "--id", "42"]).unwrap();
        match by_id.command {
            Commands::Capture {
                command: CaptureCommands::Window(args),
            } => {
                assert_eq!(
                    args.selection.to_selector().unwrap(),
                    WindowSelector::Id { id: 42 }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        let active = parse(&["capture", "window", "--active"]).unwrap();
        match active.command {
            Commands::Capture {
                command: CaptureCommands::Window(args),
            } => {
                assert_eq!(
                    args.selection.to_selector().unwrap(),
                    WindowSelector::Active { active: true }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Invalid combinations
        for bad in [
            vec!["capture", "window"],
            vec!["capture", "window", "--id", "1", "--app", "Code"],
            vec!["capture", "window", "--app", "Code", "--active"],
            vec!["capture", "window", "--id", "1", "--title", "x"],
            vec!["capture", "window", "--active", "--index", "0"],
            vec!["capture", "window", "--app", "Code", "--title", "("],
            vec!["capture", "window", "--app", "Code", "--index", "-1"],
        ] {
            let cli = parse(&bad).unwrap();
            match cli.command {
                Commands::Capture {
                    command: CaptureCommands::Window(args),
                } => assert!(
                    args.selection.to_selector().is_err(),
                    "expected err for {bad:?}"
                ),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn parses_capture_output_formats_and_validates_quality() {
        let jpg = parse(&["capture", "screen", "-o", "shot.JPG"]).unwrap();
        match jpg.command {
            Commands::Capture {
                command: CaptureCommands::Screen(args),
            } => {
                assert_eq!(args.output.resolved_format().unwrap(), CliImageFormat::Jpeg);
            }
            _ => unreachable!(),
        }

        let conflict = parse(&["capture", "screen", "-o", "shot.png", "--format", "jpg"]).unwrap();
        match conflict.command {
            Commands::Capture {
                command: CaptureCommands::Screen(args),
            } => {
                assert!(args.output.validate().is_err());
            }
            _ => unreachable!(),
        }

        let q_png = parse(&["capture", "screen", "--quality", "0.7"]).unwrap();
        match q_png.command {
            Commands::Capture {
                command: CaptureCommands::Screen(args),
            } => {
                assert!(args.output.validate().is_err());
            }
            _ => unreachable!(),
        }

        let q_jpg = parse(&[
            "capture",
            "screen",
            "--format",
            "jpg",
            "--quality",
            "0.8",
            "--max-dimension",
            "1568",
            "--cursor",
        ])
        .unwrap();
        match q_jpg.command {
            Commands::Capture {
                command: CaptureCommands::Screen(args),
            } => {
                let opts = args.output.to_capture_options(true).unwrap();
                assert_eq!(opts.format, CliImageFormat::Jpeg);
                assert_eq!(opts.quality, Some(0.8));
                assert_eq!(opts.max_dimension, Some(1568));
                assert!(opts.show_cursor);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn parses_record_commands_and_rejects_bad_flags() {
        assert!(parse(&["record", "screen", "--display", "all"]).is_err());

        let rec = parse(&[
            "record",
            "screen",
            "--display",
            "3",
            "-o",
            "demo.mp4",
            "--quality",
            "low",
            "--fps",
            "60",
            "--no-cursor",
            "--system-audio",
            "--mic",
            "--duration",
            "2.5",
        ])
        .unwrap();
        match rec.command {
            Commands::Record {
                command: RecordCommands::Screen(args),
            } => {
                assert_eq!(args.display, DisplaySelector::Id(3));
                let opts = args.output.to_recording_options().unwrap();
                assert_eq!(opts.format, CliVideoFormat::Mp4);
                assert_eq!(opts.quality, CliVideoQuality::Low);
                assert_eq!(opts.fps, 60);
                assert!(!opts.show_cursor);
                assert!(opts.system_audio);
                assert!(opts.microphone);
            }
            _ => unreachable!(),
        }

        for bad in [
            vec!["record", "screen", "-o", "shot.png"],
            vec!["record", "screen", "-o", "no_ext"],
            vec!["record", "screen", "-o", "-"],
            vec!["record", "screen", "-o", "a.mov", "--format", "mp4"],
            vec!["record", "screen", "--fps", "24"],
            vec!["record", "screen", "--duration", "0"],
            vec!["record", "screen", "--duration", "5", "--detach"],
        ] {
            let cli = parse(&bad).unwrap();
            match cli.command {
                Commands::Record {
                    command: RecordCommands::Screen(args),
                } => assert!(args.output.validate().is_err(), "expected err for {bad:?}"),
                _ => unreachable!(),
            }
        }

        let stop = parse(&["record", "stop", "-o", "-"]).unwrap();
        match stop.command {
            Commands::Record {
                command: RecordCommands::Stop(args),
            } => assert!(args.validate().is_err()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn parses_measure_with_negative_at_and_box_and_validates() {
        let cli = parse(&[
            "measure",
            "image",
            "shot.png",
            "--at",
            "120,80",
            "--at",
            "-5,10",
            "--at=-1,-2",
            "--box",
            "0,0,400,100",
            "--box",
            "-10,-10,20,20",
            "--axis",
            "horizontal",
            "--tolerance",
            "0",
            "--no-snap",
            "--pixels",
            "--scale",
            "1.5",
        ])
        .unwrap();
        match cli.command {
            Commands::Measure {
                command: MeasureCommands::Image(args),
            } => {
                assert!(args.validate().is_ok());
                let req = args.measure.to_request();
                assert_eq!(req.points.len(), 3);
                assert_eq!(req.points[1], MeasurePoint { x: -5.0, y: 10.0 });
                assert_eq!(req.boxes.len(), 2);
                assert_eq!(req.boxes[1], CliRect::new(-10.0, -10.0, 20.0, 20.0));
                assert_eq!(req.axis, MeasureAxis::Horizontal);
                assert_eq!(req.tolerance, 0);
                assert!(!req.snap);
                assert!(req.inputs_are_pixels);
                assert_eq!(args.scale, Some(1.5));
            }
            _ => unreachable!(),
        }

        // Negative tolerance is rejected
        let neg_tol = parse(&[
            "measure",
            "image",
            "shot.png",
            "--at",
            "1,1",
            "--tolerance",
            "-1",
        ])
        .unwrap();
        match neg_tol.command {
            Commands::Measure {
                command: MeasureCommands::Image(args),
            } => assert!(args.validate().is_err()),
            _ => unreachable!(),
        }

        // Over-range tolerance is rejected
        let big_tol = parse(&[
            "measure",
            "image",
            "shot.png",
            "--at",
            "1,1",
            "--tolerance",
            "65",
        ])
        .unwrap();
        match big_tol.command {
            Commands::Measure {
                command: MeasureCommands::Image(args),
            } => assert!(args.validate().is_err()),
            _ => unreachable!(),
        }

        // measure screen rejects --display all
        assert!(parse(&["measure", "screen", "--display", "all", "--at", "1,1"]).is_err());

        // --keep rejects non-png file and '-'
        let keep_jpg = parse(&["measure", "screen", "--at", "1,1", "--keep", "shot.jpg"]).unwrap();
        match keep_jpg.command {
            Commands::Measure {
                command: MeasureCommands::Screen(args),
            } => assert!(args.keep.validate().is_err()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn parses_open_trigger_daemon_and_hidden_mcp() {
        let open = parse(&["open", "snapshotty://capture-area"]).unwrap();
        assert!(
            matches!(open.command, Commands::Open(ref a) if a.url == "snapshotty://capture-area")
        );

        let trig = parse(&["trigger", "capture-area", "--no-launch"]).unwrap();
        assert!(trig.global.no_launch);
        assert!(
            matches!(trig.command, Commands::Trigger(ref a) if a.action == "capture-area" && a.files.is_empty())
        );

        let trig_files = parse(&[
            "trigger",
            "file-picker",
            "--file",
            "a.png",
            "--file",
            "b.mp4",
        ])
        .unwrap();
        assert!(matches!(
            trig_files.command,
            Commands::Trigger(ref a)
                if a.action == "file-picker"
                    && a.files == vec!["a.png".to_string(), "b.mp4".to_string()]
        ));

        let daemon = parse(&["daemon"]).unwrap();
        assert!(matches!(daemon.command, Commands::Daemon));

        let mcp = parse(&["mcp", "--session", "tok", "--timeout", "45"]).unwrap();
        assert_eq!(mcp.global.timeout, Some(45.0));
        assert!(matches!(mcp.command, Commands::Mcp(ref a) if a.session.as_deref() == Some("tok")));

        let cmd = Cli::command();
        let mcp_sub = cmd.find_subcommand("mcp").unwrap();
        assert!(mcp_sub.is_hide_set());
    }

    #[test]
    fn global_flags_work_before_and_after_subcommands() {
        let cli = parse(&[
            "list",
            "windows",
            "--app",
            "Code",
            "--all",
            "--json",
            "--timeout",
            "5",
            "--no-launch",
        ])
        .unwrap();
        assert!(cli.global.json);
        assert_eq!(cli.global.timeout, Some(5.0));
        assert!(cli.global.no_launch);

        let zero_to = parse(&["status", "--timeout", "0"]).unwrap();
        assert!(zero_to.global.validate().is_err());
    }
}
