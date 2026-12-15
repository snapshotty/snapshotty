//! Snapshotty Automation Canvas: an n8n-style node editor over `AutomationCanvasGraph`.
//!
//! The canvas edits the real automation model (`Trigger -> Source -> Steps`):
//! * palette of triggers, sources and every step kind (click-to-add or drag onto the canvas),
//! * pan / zoom Cairo canvas with Bézier wires, True/False ports on Condition nodes,
//!   drag-to-link, auto layout, undo/redo snapshots,
//! * `AutomationChainValidator` badges + tooltips and a bottom issue list,
//! * inspector that edits the selected node's real configuration,
//! * Test Run (validation-only dry walk that simulates payload kinds step by step),
//! * Save → `ctx.automations` + `ctx.sync_config_toml()`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use snapshotty_automations::{
    Automation, AutomationCanvasGraph, AutomationCanvasLink, AutomationCanvasNodeId,
    AutomationCaptureEventKind, AutomationCaptureMode, AutomationChainIssue,
    AutomationChainIssueReason, AutomationChainValidator, AutomationConditionMatch,
    AutomationConditionOtherwise, AutomationConvertConfig, AutomationFailurePolicy,
    AutomationFolderRef, AutomationHttpMethod, AutomationInvocation, AutomationMissingField,
    AutomationPayloadKind, AutomationPredicate, AutomationRecordingOutput, AutomationResizeMode,
    AutomationSource, AutomationStep, AutomationStepAction, AutomationStepContent,
    AutomationStepKind, AutomationStore, AutomationTrigger, AutomationUploadDestination,
    AutomationValidationChecks, OptimizeImageFormat, step_accepts, step_produces,
};
use snapshotty_core::Point;
use uuid::Uuid;

use crate::state::AppContext;

type NodeId = AutomationCanvasNodeId;

const MIN_ZOOM: f64 = 0.25;
const MAX_ZOOM: f64 = 3.0;
const PORT_HIT_RADIUS: f64 = 12.0;
const UNDO_LIMIT: usize = 120;

// =============================================================================
// Presentation helpers (labels, glyphs, categories, summaries)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Trigger,
    Source,
    Transform,
    Deliver,
    Integrations,
    Control,
    Ai,
}

impl Category {
    fn color(self) -> (f64, f64, f64) {
        match self {
            Self::Trigger => (0.96, 0.62, 0.20),
            Self::Source => (0.25, 0.55, 0.96),
            Self::Transform => (0.58, 0.40, 0.92),
            Self::Deliver => (0.20, 0.72, 0.45),
            Self::Integrations => (0.12, 0.70, 0.74),
            Self::Control => (0.93, 0.76, 0.18),
            Self::Ai => (0.93, 0.35, 0.62),
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Trigger => "Triggers",
            Self::Source => "Sources",
            Self::Transform => "Transform",
            Self::Deliver => "Deliver",
            Self::Integrations => "Integrations",
            Self::Control => "Control",
            Self::Ai => "AI",
        }
    }
}

fn step_category(kind: AutomationStepKind) -> Category {
    use AutomationStepKind as K;
    match kind {
        K::ApplyCanvasPreset
        | K::Resize
        | K::Convert
        | K::StripMetadata
        | K::Ocr
        | K::Translate
        | K::ConvertToGif => Category::Transform,
        K::CopyImage
        | K::CopyFile
        | K::ShowQuickAccess
        | K::OpenAnnotate
        | K::Notify
        | K::Upload
        | K::CopyLink
        | K::CopyText
        | K::SaveToFolder
        | K::Reveal
        | K::Pin
        | K::UploadAndCopyLink => Category::Deliver,
        K::Webhook | K::RunScript | K::RunShortcut | K::ShareSheet | K::OpenInApp => {
            Category::Integrations
        }
        K::Condition | K::Stop | K::RunAutomation | K::Ask => Category::Control,
        K::Redact | K::AiAnnotate => Category::Ai,
    }
}

fn step_glyph(kind: AutomationStepKind) -> &'static str {
    use AutomationStepKind as K;
    match kind {
        K::ApplyCanvasPreset => "▣",
        K::Resize => "⇲",
        K::Convert => "⇄",
        K::StripMetadata => "⌧",
        K::Ocr => "T",
        K::Translate => "文",
        K::ConvertToGif => "▶",
        K::CopyImage => "⧉",
        K::CopyFile => "❐",
        K::ShowQuickAccess => "▤",
        K::OpenAnnotate => "✎",
        K::Notify => "◉",
        K::Upload => "⇪",
        K::CopyLink => "∞",
        K::CopyText => "¶",
        K::SaveToFolder => "▾",
        K::Reveal => "⌕",
        K::Pin => "⌖",
        K::Webhook => "↯",
        K::RunScript => "$",
        K::RunShortcut => "⌘",
        K::ShareSheet => "⇧",
        K::OpenInApp => "↗",
        K::Condition => "⑂",
        K::Stop => "■",
        K::RunAutomation => "↻",
        K::Ask => "?",
        K::Redact => "▮",
        K::AiAnnotate => "✦",
        K::UploadAndCopyLink => "⇪",
    }
}

fn step_blurb(kind: AutomationStepKind) -> &'static str {
    use AutomationStepKind as K;
    match kind {
        K::ApplyCanvasPreset => "Frame the image with a canvas preset",
        K::Resize => "Scale the image down",
        K::Convert => "Re-encode the image",
        K::StripMetadata => "Remove EXIF / location data",
        K::Ocr => "Recognize text in the image",
        K::Translate => "Translate recognized text",
        K::ConvertToGif => "Turn a recording into a GIF",
        K::CopyImage => "Copy the image to the clipboard",
        K::CopyFile => "Copy the file to the clipboard",
        K::ShowQuickAccess => "Show the Quick Access card",
        K::OpenAnnotate => "Open the annotation editor",
        K::Notify => "Show a desktop notification",
        K::Upload => "Upload to a cloud destination",
        K::CopyLink => "Copy the uploaded link",
        K::CopyText => "Copy text from a template",
        K::SaveToFolder => "Save a copy into a folder",
        K::Reveal => "Reveal the file in the file manager",
        K::Pin => "Pin the image on screen",
        K::Webhook => "Send an HTTP request",
        K::RunScript => "Run a shell script",
        K::RunShortcut => "Run a desktop action",
        K::ShareSheet => "Share through a service",
        K::OpenInApp => "Open in another app",
        K::Condition => "Branch on predicates",
        K::Stop => "End the run",
        K::RunAutomation => "Run another automation",
        K::Ask => "Ask what to do next",
        K::Redact => "Hide sensitive content",
        K::AiAnnotate => "Describe the image with AI",
        K::UploadAndCopyLink => "Legacy upload + copy link",
    }
}

fn capture_mode_label(mode: AutomationCaptureMode) -> &'static str {
    match mode {
        AutomationCaptureMode::Area => "Capture Area",
        AutomationCaptureMode::Fullscreen => "Capture Fullscreen",
        AutomationCaptureMode::ActiveWindow => "Capture Active Window",
        AutomationCaptureMode::ApplicationWindow => "Capture App Window",
        AutomationCaptureMode::RecordingArea => "Record Area",
        AutomationCaptureMode::RecordingWindow => "Record Window",
        AutomationCaptureMode::Scrolling => "Scrolling Capture",
    }
}

fn invocation_label(inv: AutomationInvocation) -> &'static str {
    match inv {
        AutomationInvocation::Hotkey => "Hotkey",
        AutomationInvocation::UrlScheme => "URL scheme",
        AutomationInvocation::Cli => "CLI",
        AutomationInvocation::MenuBar => "Menu bar",
        AutomationInvocation::QuickAccess => "Quick Access",
        AutomationInvocation::History => "History",
        AutomationInvocation::AppIntent => "App intent",
        AutomationInvocation::Retry => "Retry",
        AutomationInvocation::FileManager => "File manager",
        AutomationInvocation::MenuBarDrop => "Menu bar drop",
        AutomationInvocation::AfterCapture => "After capture",
        AutomationInvocation::CaptureToolbar => "Capture toolbar",
        AutomationInvocation::CaptureSaved => "Capture saved",
        AutomationInvocation::ClipboardChange => "Clipboard change",
        AutomationInvocation::FolderWatch => "Folder watch",
    }
}

fn payload_name(kind: AutomationPayloadKind) -> &'static str {
    match kind {
        AutomationPayloadKind::Image => "image",
        AutomationPayloadKind::Video => "video",
        AutomationPayloadKind::Gif => "gif",
        AutomationPayloadKind::Text => "text",
        AutomationPayloadKind::Link => "link",
    }
}

fn kinds_text(kinds: &BTreeSet<AutomationPayloadKind>) -> String {
    if kinds.is_empty() {
        return "nothing".to_string();
    }
    kinds
        .iter()
        .map(|k| payload_name(*k))
        .collect::<Vec<_>>()
        .join(" / ")
}

fn format_label(f: OptimizeImageFormat) -> &'static str {
    match f {
        OptimizeImageFormat::Original => "Original",
        OptimizeImageFormat::Png => "PNG",
        OptimizeImageFormat::Jpeg => "JPEG",
        OptimizeImageFormat::Webp => "WebP",
        OptimizeImageFormat::Heic => "HEIC",
        OptimizeImageFormat::Avif => "AVIF",
    }
}

fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > max {
        let cut: String = line.chars().take(max).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

fn trigger_summary(automation: &Automation) -> String {
    let mut parts: Vec<String> = Vec::new();
    for t in &automation.triggers {
        match t {
            AutomationTrigger::Hotkey(sc) => parts.push(sc.format_display()),
            AutomationTrigger::MenuBar => parts.push("Menu bar".into()),
            AutomationTrigger::QuickAccessAction => parts.push("Quick Access".into()),
            AutomationTrigger::HistoryAction => parts.push("History".into()),
            AutomationTrigger::FileManagerQuickAction => parts.push("File manager".into()),
            AutomationTrigger::CaptureToolbar => parts.push("Capture toolbar".into()),
            AutomationTrigger::CaptureSaved { kinds } => {
                let k: Vec<&str> = kinds.iter().map(|k| k.raw_value()).collect();
                parts.push(format!("Saved: {}", k.join("+")));
            }
            AutomationTrigger::ClipboardChange => parts.push("Clipboard".into()),
            AutomationTrigger::FolderWatch { .. } => parts.push("Folder watch".into()),
            AutomationTrigger::Unsupported(_) => parts.push("Unsupported".into()),
        }
    }
    if parts.is_empty() {
        "Manual only".to_string()
    } else {
        parts.join(" · ")
    }
}

fn source_label(source: &AutomationSource) -> String {
    match source {
        AutomationSource::Capture {
            mode,
            recording_output,
            ..
        } => {
            if mode.is_recording() && *recording_output == AutomationRecordingOutput::Gif {
                format!("{} → GIF", capture_mode_label(*mode))
            } else {
                capture_mode_label(*mode).to_string()
            }
        }
        AutomationSource::Input => "Input (file / text)".to_string(),
        AutomationSource::ClipboardImage => "Clipboard Image".to_string(),
        AutomationSource::Unsupported(_) => "Unsupported source".to_string(),
    }
}

fn folder_label(folder: Option<AutomationFolderRef>, path: Option<&str>) -> String {
    match (folder, path) {
        (_, Some(p)) if !p.trim().is_empty() => p.to_string(),
        (Some(AutomationFolderRef::ExportDirectory), _) => "Export directory".to_string(),
        (Some(AutomationFolderRef::Bookmark(_)), _) => "Saved folder bookmark".to_string(),
        _ => "No folder chosen".to_string(),
    }
}

fn step_title_and_subtitle(
    step: &AutomationStep,
    store_lookup: &dyn Fn(Uuid) -> Option<String>,
) -> (String, String) {
    let Some(action) = step.action() else {
        return ("Unsupported step".to_string(), step.kind_label());
    };
    let kind = action.kind();
    let title = kind.display_name().to_string();
    use AutomationStepAction as A;
    let sub = match action {
        A::Resize(c) => match c.mode {
            AutomationResizeMode::MaxDimension => format!("max {} px", c.clamped_max_dimension()),
            AutomationResizeMode::ScalePercent => format!("{}%", c.clamped_scale_percent()),
        },
        A::Convert(c) => format!("{} · q{}", format_label(c.format), c.quality.clamp(1, 100)),
        A::Ocr(c) => c
            .language_identifier
            .clone()
            .unwrap_or_else(|| "automatic language".into()),
        A::Translate(c) => c
            .target_language
            .clone()
            .map(|l| format!("to {l}"))
            .unwrap_or_else(|| "system language".into()),
        A::ConvertToGif(c) => format!("{} fps · {} px", c.fps, c.max_width),
        A::Upload(c) => match c.destination {
            AutomationUploadDestination::Default => "default uploader".into(),
            AutomationUploadDestination::CustomUploader(_) => "custom uploader".into(),
        },
        A::CopyLink(c) => format!("{:?}", c.style).to_lowercase(),
        A::CopyText(c) => first_line(&c.template, 28),
        A::SaveToFolder(c) => folder_label(c.folder, c.folder_path.as_deref()),
        A::Webhook(c) => {
            let method = match c.method {
                AutomationHttpMethod::Get => "GET",
                AutomationHttpMethod::Post => "POST",
                AutomationHttpMethod::Put => "PUT",
                AutomationHttpMethod::Patch => "PATCH",
                AutomationHttpMethod::Delete => "DELETE",
            };
            if c.url.trim().is_empty() {
                format!("{method} · no URL")
            } else {
                format!("{method} {}", first_line(&c.url, 24))
            }
        }
        A::RunScript(c) => {
            if c.script.trim().is_empty() {
                "empty script".into()
            } else {
                first_line(&c.script, 30)
            }
        }
        A::RunShortcut(c) => {
            if c.name.trim().is_empty() {
                "no action name".into()
            } else {
                c.name.clone()
            }
        }
        A::ShareSheet(c) => c.service.token().to_string(),
        A::OpenInApp(c) => {
            if c.app_name.trim().is_empty() {
                "no app chosen".into()
            } else {
                c.app_name.clone()
            }
        }
        A::Condition(c) => {
            let tail = match c.otherwise {
                AutomationConditionOtherwise::Stop => "else stop".to_string(),
                AutomationConditionOtherwise::Skip(n) => format!("else skip {n}"),
            };
            format!("{} test(s) · {tail}", c.predicates.len())
        }
        A::RunAutomation(c) => c
            .automation_id
            .and_then(store_lookup)
            .unwrap_or_else(|| "no automation chosen".into()),
        A::Ask(c) => first_line(&c.prompt, 30),
        A::Redact(c) => format!("{} categories", c.categories.len()),
        A::AiAnnotate(c) => first_line(&c.prompt, 30),
        _ => step_blurb(kind).to_string(),
    };
    (title, sub)
}

// =============================================================================
// Validation → badges
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Warning,
    Error,
}

#[derive(Debug, Clone)]
struct Badge {
    node: NodeId,
    level: Level,
    text: String,
}

fn missing_field_text(field: &AutomationMissingField) -> String {
    match field {
        AutomationMissingField::Folder => "choose a destination folder".into(),
        AutomationMissingField::Template => "the template is empty".into(),
        AutomationMissingField::CanvasPreset => "pick a canvas preset".into(),
        AutomationMissingField::OptimizePreset => "pick an optimize preset".into(),
        AutomationMissingField::Uploader => "the selected uploader no longer exists".into(),
        AutomationMissingField::WebhookUrl => "enter a valid https:// webhook URL".into(),
        AutomationMissingField::Script => "the script is empty".into(),
        AutomationMissingField::Shortcut => "enter the desktop action name".into(),
        AutomationMissingField::App => "choose an app".into(),
        AutomationMissingField::Secret(name) => format!("secret “{name}” is not defined"),
        AutomationMissingField::Automation => "choose an automation to run".into(),
        AutomationMissingField::Choices => "add at least one choice".into(),
        AutomationMissingField::Condition => "add at least one valid predicate".into(),
        AutomationMissingField::SkipRange => "the skip range is invalid".into(),
    }
}

fn issue_text(issue: &AutomationChainIssue, graph: &AutomationCanvasGraph) -> (Level, String) {
    let name = graph
        .step(issue.step_id)
        .map(|s| match s.action() {
            Some(a) => a.kind().display_name().to_string(),
            None => s.kind_label(),
        })
        .unwrap_or_else(|| "Step".to_string());
    match &issue.reason {
        AutomationChainIssueReason::Needs(kinds) => (
            Level::Error,
            format!(
                "{name}: needs {} but the steps before it do not provide it",
                kinds_text(kinds)
            ),
        ),
        AutomationChainIssueReason::MissingConfig(field) => {
            let level = if *field == AutomationMissingField::Condition {
                Level::Error
            } else {
                Level::Warning
            };
            (level, format!("{name}: {}", missing_field_text(field)))
        }
        AutomationChainIssueReason::Recursion => (
            Level::Error,
            format!("{name}: would run an automation that runs this one again (recursion)"),
        ),
        AutomationChainIssueReason::TargetCannotRun => (
            Level::Error,
            format!("{name}: the chosen automation cannot run (missing, disabled or too deep)"),
        ),
        AutomationChainIssueReason::RedactAfterNetwork => (
            Level::Warning,
            format!("{name}: runs after a step that already sent content off this device"),
        ),
    }
}

// =============================================================================
// Dry run (validation-only walk that simulates payload kinds step by step)
// =============================================================================

fn predicate_preview(
    pred: &AutomationPredicate,
    source: &AutomationSource,
    payload: &BTreeSet<AutomationPayloadKind>,
) -> String {
    match pred {
        AutomationPredicate::CaptureMode(modes) => match source.capture_spec() {
            Some(spec) => {
                let hit = modes.contains(&spec.mode);
                format!(
                    "capture mode is {} → {}",
                    capture_mode_label(spec.mode),
                    if hit { "true" } else { "false" }
                )
            }
            None => "capture mode: no capture in this run → false".to_string(),
        },
        AutomationPredicate::FileKind(kinds) => {
            let hit = kinds
                .iter()
                .any(|k| payload.contains(&AutomationPayloadKind::from(*k)));
            format!(
                "payload file kind matches [{}] → {}",
                kinds
                    .iter()
                    .map(|k| k.raw_value())
                    .collect::<Vec<_>>()
                    .join(", "),
                if hit { "true" } else { "false" }
            )
        }
        AutomationPredicate::Invocation(list) => format!(
            "starts from one of [{}] → decided when the run starts",
            list.iter()
                .map(|i| invocation_label(*i))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AutomationPredicate::FrontmostApp { bundle_ids, negate } => format!(
            "frontmost app {} [{}] → decided at run time",
            if *negate { "is not" } else { "is" },
            bundle_ids.join(", ")
        ),
        AutomationPredicate::PixelSize { .. } => {
            "pixel size test → decided from the captured image".to_string()
        }
        AutomationPredicate::FileSize { .. } => {
            "file size test → decided from the saved file".to_string()
        }
        AutomationPredicate::HasText { contains } => format!(
            "text {}→ decided from the recognized text",
            contains
                .as_deref()
                .map(|c| format!("contains “{c}” "))
                .unwrap_or_default()
        ),
        AutomationPredicate::Unsupported(_) => {
            "unsupported predicate → treated as false".to_string()
        }
    }
}

fn dry_run_report(
    flat: &Automation,
    issues: &[AutomationChainIssue],
    graph: &AutomationCanvasGraph,
    store_lookup: &dyn Fn(Uuid) -> Option<String>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("Dry run of “{}”\n", flat.name));
    out.push_str("Validation-only walk: no step is executed and nothing leaves this device.\n\n");
    out.push_str(&format!("Trigger : {}\n", trigger_summary(flat)));
    out.push_str(&format!("Source  : {}\n", source_label(&flat.source)));
    let mut payload = flat.source.initial_payload_kinds();
    out.push_str(&format!("Payload : {}\n\n", kinds_text(&payload)));

    let blocking: Vec<&AutomationChainIssue> = issues.iter().filter(|i| i.blocks_run()).collect();
    let mut aborted = false;
    let total = flat.steps.len();
    if total == 0 {
        out.push_str("No steps are connected to the Source node.\n");
    }
    for (index, step) in flat.steps.iter().enumerate() {
        let n = index + 1;
        let Some(action) = step.action() else {
            out.push_str(&format!(
                "{n:>2}. ⚠ unsupported step “{}” would be skipped\n",
                step.kind_label()
            ));
            continue;
        };
        let (title, sub) = step_title_and_subtitle(step, store_lookup);
        if !step.enabled {
            out.push_str(&format!("{n:>2}. – {title} (disabled, skipped)\n"));
            continue;
        }
        let accepts = step_accepts(action);
        let usable: BTreeSet<AutomationPayloadKind> =
            payload.intersection(&accepts).copied().collect();
        out.push_str(&format!("{n:>2}. {title} — {sub}\n"));
        out.push_str(&format!(
            "      accepts {} · payload {}\n",
            kinds_text(&accepts),
            kinds_text(&payload)
        ));
        if usable.is_empty() {
            out.push_str(&format!(
                "      ✗ cannot run: no matching payload (needs {})\n",
                kinds_text(&accepts)
            ));
            match step.on_failure {
                AutomationFailurePolicy::Stop => {
                    out.push_str("      on failure: Stop → the run would end here\n");
                    aborted = true;
                    break;
                }
                AutomationFailurePolicy::Continue => {
                    out.push_str("      on failure: Continue → moving on to the next step\n");
                    continue;
                }
            }
        }
        for issue in issues.iter().filter(|i| i.step_id == step.id) {
            let (level, text) = issue_text(issue, graph);
            let mark = if level == Level::Error { "✗" } else { "⚠" };
            out.push_str(&format!("      {mark} {text}\n"));
        }
        if let AutomationStepAction::Condition(cfg) = action {
            let mode = match cfg.match_mode {
                AutomationConditionMatch::All => "ALL",
                AutomationConditionMatch::Any => "ANY",
            };
            out.push_str(&format!(
                "      match {mode} of {} predicate(s):\n",
                cfg.predicates.len()
            ));
            for p in &cfg.predicates {
                out.push_str(&format!(
                    "        • {}\n",
                    predicate_preview(p, &flat.source, &payload)
                ));
            }
            match cfg.otherwise {
                AutomationConditionOtherwise::Stop => {
                    out.push_str("      True → continue · False → the run stops\n");
                }
                AutomationConditionOtherwise::Skip(skip) => {
                    let first = n + 1;
                    let last = (n + skip).min(total);
                    if first <= last {
                        out.push_str(&format!(
                            "      True → continue · False → skip steps {first}–{last}\n"
                        ));
                    } else {
                        out.push_str("      True → continue · False → nothing left to skip\n");
                    }
                }
            }
        }
        if matches!(action, AutomationStepAction::Stop) {
            out.push_str("      ■ the run ends here\n");
            aborted = true;
            break;
        }
        let produced = step_produces(action, &payload);
        if produced != payload {
            out.push_str(&format!(
                "      ⇒ payload becomes {}\n",
                kinds_text(&produced)
            ));
        }
        payload = produced;
    }

    out.push('\n');
    if aborted {
        out.push_str("Result: the walk ended early (see above).\n");
    } else {
        out.push_str(&format!(
            "Result: walk completed, final payload {}.\n",
            kinds_text(&payload)
        ));
    }
    if blocking.is_empty() {
        out.push_str("Validator: no blocking errors.\n");
    } else {
        out.push_str(&format!(
            "Validator: {} blocking error(s) — Save is disabled until they are fixed.\n",
            blocking.len()
        ));
        for issue in blocking {
            let (_, text) = issue_text(issue, graph);
            out.push_str(&format!("  ✗ {text}\n"));
        }
    }
    let warnings: Vec<&AutomationChainIssue> = issues.iter().filter(|i| !i.blocks_run()).collect();
    for issue in warnings {
        let (_, text) = issue_text(issue, graph);
        out.push_str(&format!("  ⚠ {text}\n"));
    }
    let detached = graph.detached_chains();
    if !detached.is_empty() {
        out.push_str("\nDetached (not part of the run chain, never executed):\n");
        for chain in detached {
            let names: Vec<String> = chain
                .iter()
                .filter_map(|id| graph.step(*id))
                .map(|s| step_title_and_subtitle(s, store_lookup).0)
                .collect();
            out.push_str(&format!("  • {}\n", names.join(" → ")));
        }
    }
    out
}

// =============================================================================
// Editor state (model + view transform + undo)
// =============================================================================

#[derive(Clone)]
struct Snapshot {
    automation: Automation,
    graph: AutomationCanvasGraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Port {
    Out,
    True,
    False,
}

enum Drag {
    None,
    MoveNodes {
        origins: Vec<(NodeId, Point)>,
        moved: bool,
    },
    Link {
        from: NodeId,
        #[allow(dead_code)]
        port: Port,
        cur: Point,
    },
    Pan {
        start_pan: (f64, f64),
    },
}

struct Editor {
    automation: Automation,
    graph: AutomationCanvasGraph,
    is_new: bool,
    dirty: bool,
    selection: Vec<NodeId>,
    selected_link: Option<AutomationCanvasLink>,
    pan: (f64, f64),
    zoom: f64,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    last_edit_key: Option<String>,
    drag: Drag,
    drag_start: (f64, f64),
    issues: Vec<AutomationChainIssue>,
    badges: Vec<Badge>,
}

fn out_port_point(graph: &AutomationCanvasGraph, node: NodeId, port: Port) -> Point {
    let f = graph.frame(node);
    let cy = f.y + f.height * 0.5;
    match port {
        Port::Out => Point::new(f.max_x(), cy),
        Port::True => Point::new(f.max_x(), cy - 14.0),
        Port::False => Point::new(f.max_x(), cy + 14.0),
    }
}

fn in_port_point(graph: &AutomationCanvasGraph, node: NodeId) -> Point {
    let f = graph.frame(node);
    Point::new(f.x, f.y + f.height * 0.5)
}

fn bezier_points(a: Point, b: Point) -> [Point; 4] {
    let dx = ((b.x - a.x).abs() * 0.5).max(60.0);
    [a, Point::new(a.x + dx, a.y), Point::new(b.x - dx, b.y), b]
}

fn bezier_at(p: &[Point; 4], t: f64) -> Point {
    let u = 1.0 - t;
    let x = u * u * u * p[0].x
        + 3.0 * u * u * t * p[1].x
        + 3.0 * u * t * t * p[2].x
        + t * t * t * p[3].x;
    let y = u * u * u * p[0].y
        + 3.0 * u * u * t * p[1].y
        + 3.0 * u * t * t * p[2].y
        + t * t * t * p[3].y;
    Point::new(x, y)
}

fn is_condition(graph: &AutomationCanvasGraph, node: NodeId) -> bool {
    node.step_id()
        .and_then(|id| graph.step(id))
        .and_then(|s| s.action())
        .map(|a| matches!(a, AutomationStepAction::Condition(_)))
        .unwrap_or(false)
}

fn is_stop(graph: &AutomationCanvasGraph, node: NodeId) -> bool {
    node.step_id()
        .and_then(|id| graph.step(id))
        .and_then(|s| s.action())
        .map(|a| matches!(a, AutomationStepAction::Stop))
        .unwrap_or(false)
}

fn out_ports(graph: &AutomationCanvasGraph, node: NodeId) -> Vec<Port> {
    if is_stop(graph, node) {
        Vec::new()
    } else if is_condition(graph, node) {
        vec![Port::True, Port::False]
    } else {
        vec![Port::Out]
    }
}

impl Editor {
    fn new(automation: Automation, is_new: bool) -> Self {
        let graph = AutomationCanvasGraph::from_automation(&automation);
        Self {
            automation,
            graph,
            is_new,
            dirty: false,
            selection: Vec::new(),
            selected_link: None,
            pan: (80.0, 120.0),
            zoom: 1.0,
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit_key: None,
            drag: Drag::None,
            drag_start: (0.0, 0.0),
            issues: Vec::new(),
            badges: Vec::new(),
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            automation: self.automation.clone(),
            graph: self.graph.clone(),
        }
    }

    fn push_undo(&mut self) {
        self.undo.push(self.snapshot());
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.last_edit_key = None;
        self.dirty = true;
    }

    fn restore(&mut self, snap: Snapshot) {
        let name = self.automation.name.clone();
        let enabled = self.automation.enabled;
        self.automation = snap.automation;
        self.automation.name = name;
        self.automation.enabled = enabled;
        self.graph = snap.graph;
        let nodes = self.graph.all_nodes();
        self.selection.retain(|n| nodes.contains(n));
        if let Some(link) = self.selected_link
            && !self.graph.links().contains(&link)
        {
            self.selected_link = None;
        }
        self.last_edit_key = None;
        self.dirty = true;
    }

    fn undo(&mut self) -> bool {
        let Some(snap) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(snap);
        true
    }

    fn redo(&mut self) -> bool {
        let Some(snap) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(snap);
        true
    }

    fn screen_to_graph(&self, x: f64, y: f64) -> Point {
        Point::new((x - self.pan.0) / self.zoom, (y - self.pan.1) / self.zoom)
    }

    fn graph_to_screen(&self, p: Point) -> (f64, f64) {
        (p.x * self.zoom + self.pan.0, p.y * self.zoom + self.pan.1)
    }

    fn zoom_at(&mut self, factor: f64, sx: f64, sy: f64) {
        let old = self.zoom;
        let new = (old * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new - old).abs() < f64::EPSILON {
            return;
        }
        let ratio = new / old;
        self.pan.0 = sx - (sx - self.pan.0) * ratio;
        self.pan.1 = sy - (sy - self.pan.1) * ratio;
        self.zoom = new;
    }

    fn fit(&mut self, width: f64, height: f64) {
        let b = self.graph.bounds();
        if width < 50.0 || height < 50.0 || b.width <= 0.0 || b.height <= 0.0 {
            return;
        }
        let margin = 70.0;
        let zx = (width - margin * 2.0) / b.width;
        let zy = (height - margin * 2.0) / b.height;
        self.zoom = zx.min(zy).clamp(MIN_ZOOM, 1.0);
        let c = b.center();
        self.pan = (
            width * 0.5 - c.x * self.zoom,
            height * 0.5 - c.y * self.zoom,
        );
    }

    fn hit_out_port(&self, g: Point) -> Option<(NodeId, Port)> {
        let radius = PORT_HIT_RADIUS.max(PORT_HIT_RADIUS / self.zoom);
        for node in self.graph.all_nodes().into_iter().rev() {
            for port in out_ports(&self.graph, node) {
                let p = out_port_point(&self.graph, node, port);
                if (p.x - g.x).hypot(p.y - g.y) <= radius {
                    return Some((node, port));
                }
            }
        }
        None
    }

    fn hit_node(&self, g: Point) -> Option<NodeId> {
        self.graph
            .all_nodes()
            .into_iter()
            .rev()
            .find(|n| self.graph.frame(*n).contains_point(g))
    }

    fn link_geometry(&self, link: AutomationCanvasLink) -> [Point; 4] {
        let port = if is_condition(&self.graph, link.from) {
            Port::True
        } else {
            Port::Out
        };
        bezier_points(
            out_port_point(&self.graph, link.from, port),
            in_port_point(&self.graph, link.to),
        )
    }

    fn hit_link(&self, g: Point) -> Option<AutomationCanvasLink> {
        let tolerance = (8.0 / self.zoom).max(5.0);
        let mut best: Option<(f64, AutomationCanvasLink)> = None;
        for link in self.graph.links() {
            let pts = self.link_geometry(link);
            for i in 0..=32 {
                let p = bezier_at(&pts, f64::from(i) / 32.0);
                let d = (p.x - g.x).hypot(p.y - g.y);
                if d <= tolerance && best.map(|(bd, _)| d < bd).unwrap_or(true) {
                    best = Some((d, link));
                }
            }
        }
        best.map(|(_, l)| l)
    }

    fn selected_single(&self) -> Option<NodeId> {
        if self.selection.len() == 1 {
            self.selection.first().copied()
        } else {
            None
        }
    }

    fn step_count(&self) -> usize {
        self.graph.all_nodes().len().saturating_sub(2)
    }

    fn revalidate(&mut self, lookup: &dyn Fn(Uuid) -> Option<Automation>) {
        let flat = self.graph.applied_to(&self.automation);
        let checks = AutomationValidationChecks {
            canvas_preset_exists: &|_| true,
            uploader_exists: &|_| true,
            secret_exists: &|_| true,
            automation_lookup: lookup,
        };
        self.issues = AutomationChainValidator::validate_with_checks(&flat, None, &checks);

        let mut badges: Vec<Badge> = Vec::new();
        for issue in &self.issues {
            let (level, text) = issue_text(issue, &self.graph);
            badges.push(Badge {
                node: NodeId::Step(issue.step_id),
                level,
                text,
            });
        }
        for id in self.graph.detached_ids() {
            badges.push(Badge {
                node: NodeId::Step(id),
                level: Level::Warning,
                text: "Not connected to the Source chain — this step will never run".to_string(),
            });
        }
        for id in self.graph.chain() {
            if let Some(step) = self.graph.step(id)
                && matches!(step.content, AutomationStepContent::Unsupported(_))
            {
                badges.push(Badge {
                    node: NodeId::Step(id),
                    level: Level::Warning,
                    text: "Unsupported step kind (created by a newer version) — kept as is"
                        .to_string(),
                });
            }
        }
        if self.automation.triggers.is_empty() {
            badges.push(Badge {
                node: NodeId::Trigger,
                level: Level::Warning,
                text: "No trigger: the automation can only be started from the CLI or URL scheme"
                    .to_string(),
            });
        }
        let needs_input =
            !self.automation.runs_without_input() && !self.automation.has_unsupported_source();
        if needs_input
            && self
                .automation
                .triggers
                .iter()
                .any(|t| matches!(t, AutomationTrigger::Hotkey(_) | AutomationTrigger::MenuBar))
        {
            badges.push(Badge {
                node: NodeId::Trigger,
                level: Level::Warning,
                text: "Hotkey and Menu bar triggers need a capture or clipboard source; they are dropped when saving"
                    .to_string(),
            });
        }
        if self.automation.has_unsupported_source() {
            badges.push(Badge {
                node: NodeId::Source,
                level: Level::Warning,
                text: "Unsupported source kind — kept as is".to_string(),
            });
        }
        if self.step_count() > Automation::MAX_STEPS {
            badges.push(Badge {
                node: NodeId::Source,
                level: Level::Error,
                text: format!("More than {} steps", Automation::MAX_STEPS),
            });
        }
        badges.sort_by_key(|b| std::cmp::Reverse(b.level));
        self.badges = badges;
    }
}

// =============================================================================
// Palette choices
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerChoice {
    Hotkey,
    MenuBar,
    QuickAccess,
    History,
    FileManager,
    CaptureToolbar,
    CaptureSaved,
    ClipboardChange,
    FolderWatch,
}

impl TriggerChoice {
    const ALL: [Self; 9] = [
        Self::Hotkey,
        Self::MenuBar,
        Self::QuickAccess,
        Self::History,
        Self::FileManager,
        Self::CaptureToolbar,
        Self::CaptureSaved,
        Self::ClipboardChange,
        Self::FolderWatch,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Hotkey => "Hotkey",
            Self::MenuBar => "Menu Bar",
            Self::QuickAccess => "Quick Access Action",
            Self::History => "History Action",
            Self::FileManager => "File Manager Action",
            Self::CaptureToolbar => "Capture Toolbar",
            Self::CaptureSaved => "Capture Saved",
            Self::ClipboardChange => "Clipboard Change",
            Self::FolderWatch => "Folder Watch",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Hotkey => "Run with a global keyboard shortcut",
            Self::MenuBar => "List the automation in the tray menu",
            Self::QuickAccess => "Offer it as an action on Quick Access cards",
            Self::History => "Offer it as an action in the History window",
            Self::FileManager => "Offer it as a file manager quick action",
            Self::CaptureToolbar => "Offer it in the capture toolbar",
            Self::CaptureSaved => "Run whenever a screenshot or recording is saved",
            Self::ClipboardChange => "Run when an image is copied to the clipboard",
            Self::FolderWatch => "Run when a new file appears in a folder",
        }
    }
}

fn new_automation() -> Automation {
    let mut automation = Automation::new(
        "New Automation",
        AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        vec![AutomationStep::new(AutomationStepAction::CopyImage)],
    );
    automation.triggers.clear();
    automation
}

fn hex_color(c: (f64, f64, f64)) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        (c.0 * 255.0) as u8,
        (c.1 * 255.0) as u8,
        (c.2 * 255.0) as u8
    )
}

fn clear_children(container: &gtk4::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

// =============================================================================
// Window
// =============================================================================

pub struct AutomationCanvasWindow {
    ctx: Arc<AppContext>,
    window: gtk4::ApplicationWindow,
    canvas: gtk4::DrawingArea,
    state: RefCell<Editor>,
    name_entry: gtk4::Entry,
    enabled_switch: gtk4::Switch,
    zoom_label: gtk4::Label,
    banner: gtk4::Label,
    toast: gtk4::Label,
    summary_label: gtk4::Label,
    issue_box: gtk4::Box,
    inspector_box: gtk4::Box,
    undo_button: gtk4::Button,
    redo_button: gtk4::Button,
    space_down: Cell<bool>,
    loading: Cell<bool>,
    inspector_pending: Cell<bool>,
    banner_sticky: Cell<bool>,
    toast_gen: Cell<u32>,
    dark: Cell<bool>,
    pending_fit: Cell<bool>,
}

impl AutomationCanvasWindow {
    pub fn new(app: &gtk4::Application, ctx: Arc<AppContext>) -> Rc<Self> {
        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("Snapshotty Automation Canvas")
            .default_width(1280)
            .default_height(800)
            .build();
        window.add_css_class("snapshotty-window");

        // --- toolbar -------------------------------------------------------
        let name_entry = gtk4::Entry::builder()
            .placeholder_text("Automation name")
            .width_chars(26)
            .max_length(Automation::MAX_NAME_LENGTH as i32)
            .build();
        let enabled_switch = gtk4::Switch::builder().valign(gtk4::Align::Center).build();
        let undo_button = gtk4::Button::with_label("↶");
        undo_button.set_tooltip_text(Some("Undo (Ctrl+Z)"));
        let redo_button = gtk4::Button::with_label("↷");
        redo_button.set_tooltip_text(Some("Redo (Ctrl+Y)"));
        let zoom_label = gtk4::Label::new(Some("100%"));
        zoom_label.set_width_chars(5);

        let toolbar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        toolbar.add_css_class("snapshotty-toolbar");
        for (m, v) in [("top", 8), ("bottom", 8), ("start", 12), ("end", 12)] {
            match m {
                "top" => toolbar.set_margin_top(v),
                "bottom" => toolbar.set_margin_bottom(v),
                "start" => toolbar.set_margin_start(v),
                _ => toolbar.set_margin_end(v),
            }
        }
        toolbar.append(&name_entry);
        toolbar.append(&enabled_switch);
        toolbar.append(&gtk4::Label::new(Some("Enabled")));
        toolbar.append(&undo_button);
        toolbar.append(&redo_button);

        let auto_layout_button = Self::pill("Auto-layout");
        auto_layout_button.set_tooltip_text(Some("Tidy all nodes onto a clean grid"));
        let fit_button = Self::pill("Fit to view");
        let zoom_out = Self::pill("−");
        let zoom_in = Self::pill("+");
        let validate_button = Self::pill("Validate");
        let test_button = Self::pill("Test Run");
        let save_button = Self::pill("Save");
        save_button.add_css_class("snapshotty-pill-primary");
        let close_button = Self::pill("Close");
        toolbar.append(&auto_layout_button);
        toolbar.append(&fit_button);
        toolbar.append(&zoom_out);
        toolbar.append(&zoom_label);
        toolbar.append(&zoom_in);
        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        toolbar.append(&spacer);
        toolbar.append(&validate_button);
        toolbar.append(&test_button);
        toolbar.append(&save_button);
        toolbar.append(&close_button);

        // --- banner --------------------------------------------------------
        let banner = gtk4::Label::new(None);
        banner.add_css_class("error");
        banner.set_xalign(0.0);
        banner.set_wrap(true);
        banner.set_margin_start(14);
        banner.set_margin_end(14);
        banner.set_margin_bottom(4);
        banner.set_visible(false);

        // --- palette -------------------------------------------------------
        let palette_content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        palette_content.set_margin_top(10);
        palette_content.set_margin_bottom(10);
        palette_content.set_margin_start(10);
        palette_content.set_margin_end(10);
        let palette_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .min_content_width(236)
            .vexpand(true)
            .child(&palette_content)
            .build();
        palette_scroll.add_css_class("snapshotty-sidebar");

        // --- canvas --------------------------------------------------------
        let canvas = gtk4::DrawingArea::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        canvas.set_can_focus(true);
        canvas.set_content_width(520);
        canvas.set_content_height(360);
        canvas.set_has_tooltip(true);
        let toast = gtk4::Label::new(None);
        toast.add_css_class("app-notification");
        toast.set_halign(gtk4::Align::Center);
        toast.set_valign(gtk4::Align::End);
        toast.set_margin_bottom(22);
        toast.set_can_target(false);
        toast.set_visible(false);
        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&canvas));
        overlay.add_overlay(&toast);
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_overflow(gtk4::Overflow::Hidden);

        // --- inspector -----------------------------------------------------
        let inspector_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        inspector_box.set_margin_top(12);
        inspector_box.set_margin_bottom(12);
        inspector_box.set_margin_start(14);
        inspector_box.set_margin_end(14);
        let inspector_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .min_content_width(340)
            .vexpand(true)
            .child(&inspector_box)
            .build();
        inspector_scroll.add_css_class("snapshotty-glass-panel");

        let middle = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        middle.set_vexpand(true);
        middle.append(&palette_scroll);
        middle.append(&overlay);
        middle.append(&inspector_scroll);

        // --- bottom status bar ----------------------------------------------
        let summary_label = gtk4::Label::new(None);
        summary_label.set_xalign(0.0);
        summary_label.add_css_class("snapshotty-muted");
        let issue_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        let issue_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .min_content_height(70)
            .max_content_height(120)
            .propagate_natural_height(true)
            .child(&issue_box)
            .build();
        let bottom = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        bottom.add_css_class("snapshotty-bottombar");
        bottom.set_margin_top(0);
        bottom.append(&summary_label);
        bottom.append(&issue_scroll);
        {
            let w = &summary_label;
            w.set_margin_start(14);
            w.set_margin_top(6);
        }
        issue_box.set_margin_start(10);
        issue_box.set_margin_end(10);
        issue_box.set_margin_bottom(6);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&toolbar);
        root.append(&banner);
        root.append(&middle);
        root.append(&bottom);
        window.set_child(Some(&root));

        let automation = new_automation();
        let this = Rc::new(Self {
            ctx,
            window,
            canvas,
            state: RefCell::new(Editor::new(automation, true)),
            name_entry,
            enabled_switch,
            zoom_label,
            banner,
            toast,
            summary_label,
            issue_box,
            inspector_box,
            undo_button,
            redo_button,
            space_down: Cell::new(false),
            loading: Cell::new(false),
            inspector_pending: Cell::new(false),
            banner_sticky: Cell::new(false),
            toast_gen: Cell::new(0),
            dark: Cell::new(true),
            pending_fit: Cell::new(true),
        });

        this.populate_palette(&palette_content);
        this.connect_toolbar(
            &auto_layout_button,
            &fit_button,
            &zoom_out,
            &zoom_in,
            &validate_button,
            &test_button,
            &save_button,
            &close_button,
        );
        this.connect_canvas();
        this.connect_window();
        this
    }

    pub fn present(self: &Rc<Self>, automation_id: Option<Uuid>) {
        self.dark.set(self.ctx.is_dark_mode());
        let mut banner: Option<String> = None;
        let (automation, is_new) = match automation_id {
            Some(id) => {
                let found = self
                    .ctx
                    .automations
                    .read()
                    .ok()
                    .and_then(|s| s.automation(id).cloned());
                match found {
                    Some(a) => (a, false),
                    None => {
                        banner = Some(
                            "That automation no longer exists. Started a new one instead."
                                .to_string(),
                        );
                        (new_automation(), true)
                    }
                }
            }
            None => (new_automation(), true),
        };
        if is_new {
            let can_add = self
                .ctx
                .automations
                .read()
                .map(|s| s.can_add())
                .unwrap_or(false);
            if !can_add {
                banner = Some(format!(
                    "The maximum of {} automations is reached. Delete one before creating another — this new automation cannot be saved.",
                    AutomationStore::MAX_AUTOMATIONS
                ));
            }
        }
        self.loading.set(true);
        self.name_entry.set_text(&automation.name);
        self.enabled_switch.set_active(automation.enabled);
        self.loading.set(false);
        *self.state.borrow_mut() = Editor::new(automation, is_new);
        self.pending_fit.set(true);
        self.banner_sticky.set(banner.is_some());
        self.set_banner(banner.as_deref());
        self.changed();
        self.schedule_inspector();
        self.window.present();
        self.canvas.grab_focus();
        self.canvas.queue_draw();
    }

    fn pill(label: &str) -> gtk4::Button {
        let b = gtk4::Button::with_label(label);
        b.add_css_class("snapshotty-pill");
        b
    }

    // --- small UI helpers --------------------------------------------------

    fn set_banner(&self, text: Option<&str>) {
        match text {
            Some(t) if !t.is_empty() => {
                self.banner.set_label(t);
                self.banner.set_visible(true);
            }
            _ => self.banner.set_visible(false),
        }
    }

    fn show_toast(self: &Rc<Self>, message: &str) {
        self.toast.set_label(message);
        self.toast.set_visible(true);
        let generation = self.toast_gen.get().wrapping_add(1);
        self.toast_gen.set(generation);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(3200), move || {
            if let Some(this) = weak.upgrade()
                && this.toast_gen.get() == generation
            {
                this.toast.set_visible(false);
            }
        });
    }

    fn lookup_automation(&self) -> impl Fn(Uuid) -> Option<Automation> + 'static {
        let ctx = self.ctx.clone();
        move |id| {
            ctx.automations
                .read()
                .ok()
                .and_then(|s| s.automation(id).cloned())
        }
    }

    fn lookup_name(&self) -> impl Fn(Uuid) -> Option<String> + 'static {
        let ctx = self.ctx.clone();
        move |id| {
            ctx.automations
                .read()
                .ok()
                .and_then(|s| s.automation(id).map(|a| a.display_name().to_string()))
        }
    }

    /// Re-validates the chain and refreshes badges, status bar and canvas.
    fn changed(self: &Rc<Self>) {
        let lookup = self.lookup_automation();
        self.state.borrow_mut().revalidate(&lookup);
        if !self.banner_sticky.get() {
            self.banner.set_visible(false);
        }
        self.refresh_status();
        self.canvas.queue_draw();
    }

    fn schedule_inspector(self: &Rc<Self>) {
        if self.inspector_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.inspector_pending.set(false);
                this.rebuild_inspector();
            }
        });
    }

    fn refresh_status(self: &Rc<Self>) {
        let (steps, errors, warnings, badges, zoom, can_undo, can_redo, detached) = {
            let st = self.state.borrow();
            (
                st.step_count(),
                st.badges.iter().filter(|b| b.level == Level::Error).count(),
                st.badges
                    .iter()
                    .filter(|b| b.level == Level::Warning)
                    .count(),
                st.badges.clone(),
                st.zoom,
                !st.undo.is_empty(),
                !st.redo.is_empty(),
                st.graph.detached_ids().len(),
            )
        };
        self.zoom_label
            .set_label(&format!("{}%", (zoom * 100.0).round() as i32));
        self.undo_button.set_sensitive(can_undo);
        self.redo_button.set_sensitive(can_redo);
        let mut summary = format!(
            "{steps} step{} · {errors} error{} · {warnings} warning{}",
            if steps == 1 { "" } else { "s" },
            if errors == 1 { "" } else { "s" },
            if warnings == 1 { "" } else { "s" }
        );
        if detached > 0 {
            summary.push_str(&format!(" · {detached} detached"));
        }
        summary
            .push_str("   —   Ctrl+scroll zooms · middle-drag or Space+drag pans · Delete removes");
        self.summary_label.set_label(&summary);

        clear_children(&self.issue_box);
        if badges.is_empty() {
            let ok = gtk4::Label::new(Some("✓ The chain is valid. Nothing needs attention."));
            ok.set_xalign(0.0);
            ok.add_css_class("success");
            self.issue_box.append(&ok);
        }
        for badge in badges {
            let mark = if badge.level == Level::Error {
                "⛔"
            } else {
                "⚠"
            };
            let button = gtk4::Button::with_label(&format!("{mark}  {}", badge.text));
            button.add_css_class("flat");
            if let Some(label) = button
                .child()
                .and_then(|c| c.downcast::<gtk4::Label>().ok())
            {
                label.set_xalign(0.0);
                label.set_wrap(true);
            }
            let weak = Rc::downgrade(self);
            let node = badge.node;
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.select_only(node);
                }
            });
            self.issue_box.append(&button);
        }
    }

    fn select_only(self: &Rc<Self>, node: NodeId) {
        {
            let mut st = self.state.borrow_mut();
            st.selection = vec![node];
            st.selected_link = None;
        }
        self.ensure_visible(node);
        self.canvas.queue_draw();
        self.schedule_inspector();
    }

    fn ensure_visible(&self, node: NodeId) {
        let (w, h) = (
            f64::from(self.canvas.width()),
            f64::from(self.canvas.height()),
        );
        if w < 100.0 || h < 100.0 {
            return;
        }
        let mut st = self.state.borrow_mut();
        let c = st.graph.frame(node).center();
        let (sx, sy) = st.graph_to_screen(c);
        if sx < 100.0 || sx > w - 100.0 || sy < 60.0 || sy > h - 60.0 {
            st.pan = (w * 0.5 - c.x * st.zoom, h * 0.5 - c.y * st.zoom);
        }
    }

    fn fit_view(self: &Rc<Self>) {
        let (w, h) = (
            f64::from(self.canvas.width()),
            f64::from(self.canvas.height()),
        );
        if w < 100.0 || h < 100.0 {
            self.pending_fit.set(true);
        } else {
            self.state.borrow_mut().fit(w, h);
        }
        self.refresh_status();
        self.canvas.queue_draw();
    }

    // --- palette -------------------------------------------------------------

    fn palette_button(
        glyph: &str,
        label: &str,
        tooltip: &str,
        color: (f64, f64, f64),
    ) -> gtk4::Button {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let g = gtk4::Label::new(None);
        g.set_markup(&format!(
            "<span foreground=\"{}\" weight=\"bold\">{}</span>",
            hex_color(color),
            glib::markup_escape_text(glyph)
        ));
        g.set_width_chars(2);
        let t = gtk4::Label::new(Some(label));
        t.set_xalign(0.0);
        t.set_hexpand(true);
        row.append(&g);
        row.append(&t);
        let button = gtk4::Button::new();
        button.set_child(Some(&row));
        button.add_css_class("flat");
        button.set_tooltip_text(Some(tooltip));
        button
    }

    fn palette_heading(text: &str) -> gtk4::Label {
        let l = gtk4::Label::new(Some(text));
        l.set_xalign(0.0);
        l.add_css_class("heading");
        l.add_css_class("snapshotty-muted");
        l.set_margin_top(10);
        l.set_margin_bottom(2);
        l
    }

    fn populate_palette(self: &Rc<Self>, palette: &gtk4::Box) {
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search nodes"));
        palette.append(&search);
        let hint = gtk4::Label::new(Some(
            "Click to add after the selected node, or drag a step onto the canvas (drop on a wire to insert).",
        ));
        hint.set_wrap(true);
        hint.set_xalign(0.0);
        hint.add_css_class("snapshotty-muted");
        hint.add_css_class("caption");
        palette.append(&hint);

        let items: Rc<RefCell<Vec<(gtk4::Button, String)>>> = Rc::new(RefCell::new(Vec::new()));

        // Triggers
        palette.append(&Self::palette_heading(Category::Trigger.title()));
        for choice in TriggerChoice::ALL {
            let b = Self::palette_button(
                "⚡",
                choice.label(),
                choice.tooltip(),
                Category::Trigger.color(),
            );
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.add_trigger(choice);
                }
            });
            items
                .borrow_mut()
                .push((b.clone(), choice.label().to_lowercase()));
            palette.append(&b);
        }

        // Sources
        palette.append(&Self::palette_heading(Category::Source.title()));
        let sub = gtk4::Label::new(Some("Capture modes"));
        sub.set_xalign(0.0);
        sub.add_css_class("snapshotty-muted");
        sub.add_css_class("caption");
        palette.append(&sub);
        for mode in AutomationCaptureMode::ALL {
            let b = Self::palette_button(
                "◎",
                capture_mode_label(mode),
                "Start the run with a capture",
                Category::Source.color(),
            );
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_capture_source(mode);
                }
            });
            items
                .borrow_mut()
                .push((b.clone(), capture_mode_label(mode).to_lowercase()));
            palette.append(&b);
        }
        let sub = gtk4::Label::new(Some("Input"));
        sub.set_xalign(0.0);
        sub.add_css_class("snapshotty-muted");
        sub.add_css_class("caption");
        palette.append(&sub);
        for (label, tip, input) in [
            (
                "Input (file / text)",
                "Run on a file or text handed in by the caller",
                true,
            ),
            (
                "Clipboard Image",
                "Run on the image currently on the clipboard",
                false,
            ),
        ] {
            let b = Self::palette_button("◎", label, tip, Category::Source.color());
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_source(if input {
                        AutomationSource::Input
                    } else {
                        AutomationSource::ClipboardImage
                    });
                }
            });
            items.borrow_mut().push((b.clone(), label.to_lowercase()));
            palette.append(&b);
        }

        // Steps grouped by category
        for category in [
            Category::Transform,
            Category::Deliver,
            Category::Integrations,
            Category::Control,
            Category::Ai,
        ] {
            palette.append(&Self::palette_heading(category.title()));
            for kind in AutomationStepKind::ALL
                .iter()
                .copied()
                .filter(|k| !k.is_legacy() && step_category(*k) == category)
            {
                let b = Self::palette_button(
                    step_glyph(kind),
                    kind.display_name(),
                    step_blurb(kind),
                    category.color(),
                );
                let weak = Rc::downgrade(self);
                b.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.add_step(kind, None);
                    }
                });
                let source = gtk4::DragSource::new();
                source.set_actions(gdk::DragAction::COPY);
                source.set_content(Some(&gdk::ContentProvider::for_value(
                    &format!("step:{}", kind.raw_value()).to_value(),
                )));
                b.add_controller(source);
                items
                    .borrow_mut()
                    .push((b.clone(), kind.display_name().to_lowercase()));
                palette.append(&b);
            }
        }

        let items_for_search = items.clone();
        search.connect_search_changed(move |s| {
            let q = s.text().to_lowercase();
            for (button, name) in items_for_search.borrow().iter() {
                button.set_visible(q.is_empty() || name.contains(&q));
            }
        });
    }

    fn add_trigger(self: &Rc<Self>, choice: TriggerChoice) {
        if choice == TriggerChoice::Hotkey {
            self.select_only(NodeId::Trigger);
            self.show_toast("Record the shortcut in the Trigger inspector");
            return;
        }
        {
            let mut st = self.state.borrow_mut();
            st.push_undo();
            let a = &mut st.automation;
            match choice {
                TriggerChoice::Hotkey => {}
                TriggerChoice::MenuBar => a.set_shows_in_menu_bar(true),
                TriggerChoice::QuickAccess => a.set_shows_in_quick_access(true),
                TriggerChoice::History => a.set_shows_in_history(true),
                TriggerChoice::FileManager => a.set_shows_in_file_manager(true),
                TriggerChoice::CaptureToolbar => a.set_shows_in_capture_toolbar(true),
                TriggerChoice::CaptureSaved => {
                    if a.capture_event().is_none() {
                        a.set_capture_event(Some(BTreeSet::from([
                            AutomationCaptureEventKind::Screenshot,
                            AutomationCaptureEventKind::Recording,
                        ])));
                    }
                }
                TriggerChoice::ClipboardChange => a.set_runs_on_clipboard_change(true),
                TriggerChoice::FolderWatch => {
                    if a.folder_watch().is_none() {
                        a.set_folder_watch(Some((
                            Some(AutomationFolderRef::ExportDirectory),
                            None,
                        )));
                    }
                }
            }
        }
        self.select_only(NodeId::Trigger);
        self.changed();
        self.show_toast(&format!("{} trigger enabled", choice.label()));
    }

    fn set_capture_source(self: &Rc<Self>, mode: AutomationCaptureMode) {
        let (save, output) = {
            let st = self.state.borrow();
            match st.automation.source.capture_spec() {
                Some(spec) => (spec.save_to_export_directory, spec.recording_output),
                None => (false, AutomationRecordingOutput::Video),
            }
        };
        let output = if mode.is_recording() {
            output
        } else {
            AutomationRecordingOutput::Video
        };
        self.set_source(AutomationSource::Capture {
            mode,
            save_to_export_directory: save,
            recording_output: output,
        });
    }

    fn set_source(self: &Rc<Self>, source: AutomationSource) {
        {
            let mut st = self.state.borrow_mut();
            st.push_undo();
            st.automation.source = source;
        }
        self.select_only(NodeId::Source);
        self.changed();
    }

    fn add_step(self: &Rc<Self>, kind: AutomationStepKind, drop_at: Option<Point>) {
        if self.state.borrow().step_count() >= Automation::MAX_STEPS {
            self.show_toast(&format!(
                "An automation can have at most {} steps",
                Automation::MAX_STEPS
            ));
            return;
        }
        let step = AutomationStep::new(kind.default_action());
        let id = step.id;
        {
            let mut st = self.state.borrow_mut();
            st.push_undo();
            match drop_at {
                Some(pt) => {
                    let link = st.hit_link(pt).filter(|l| l.from != NodeId::Trigger);
                    match link {
                        Some(l) => st.graph.insert(step, Some(l.from), None),
                        None => st.graph.insert(step, None, Some(pt)),
                    }
                }
                None => {
                    let tail = st
                        .graph
                        .chain()
                        .last()
                        .copied()
                        .map(NodeId::Step)
                        .unwrap_or(NodeId::Source);
                    let anchor = match st.selected_single() {
                        Some(NodeId::Trigger) | None => Some(tail),
                        Some(n) => Some(n),
                    };
                    let anchor = anchor.filter(|n| !is_stop(&st.graph, *n));
                    st.graph.insert(step, anchor, None);
                }
            }
            st.selection = vec![NodeId::Step(id)];
            st.selected_link = None;
        }
        self.ensure_visible(NodeId::Step(id));
        self.changed();
        self.schedule_inspector();
    }

    // --- toolbar / window wiring --------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn connect_toolbar(
        self: &Rc<Self>,
        auto_layout: &gtk4::Button,
        fit: &gtk4::Button,
        zoom_out: &gtk4::Button,
        zoom_in: &gtk4::Button,
        validate: &gtk4::Button,
        test: &gtk4::Button,
        save: &gtk4::Button,
        close: &gtk4::Button,
    ) {
        let weak = Rc::downgrade(self);
        self.name_entry.connect_changed(move |entry| {
            if let Some(this) = weak.upgrade() {
                if this.loading.get() {
                    return;
                }
                let mut st = this.state.borrow_mut();
                st.automation.name = entry.text().to_string();
                st.dirty = true;
            }
        });
        let weak = Rc::downgrade(self);
        self.enabled_switch.connect_active_notify(move |sw| {
            if let Some(this) = weak.upgrade() {
                if this.loading.get() {
                    return;
                }
                let mut st = this.state.borrow_mut();
                st.automation.enabled = sw.is_active();
                st.dirty = true;
            }
        });
        let weak = Rc::downgrade(self);
        self.undo_button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.undo();
            }
        });
        let weak = Rc::downgrade(self);
        self.redo_button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.redo();
            }
        });
        let weak = Rc::downgrade(self);
        auto_layout.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                {
                    let mut st = this.state.borrow_mut();
                    st.push_undo();
                    st.graph.auto_layout();
                }
                this.fit_view();
                this.changed();
            }
        });
        let weak = Rc::downgrade(self);
        fit.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.fit_view();
            }
        });
        let weak = Rc::downgrade(self);
        zoom_out.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.zoom_by(1.0 / 1.2);
            }
        });
        let weak = Rc::downgrade(self);
        zoom_in.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.zoom_by(1.2);
            }
        });
        let weak = Rc::downgrade(self);
        validate.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.changed();
                let (e, w) = {
                    let st = this.state.borrow();
                    (
                        st.badges.iter().filter(|b| b.level == Level::Error).count(),
                        st.badges
                            .iter()
                            .filter(|b| b.level == Level::Warning)
                            .count(),
                    )
                };
                if e == 0 && w == 0 {
                    this.show_toast("Validator: the chain is valid");
                } else {
                    this.show_toast(&format!("Validator: {e} error(s), {w} warning(s)"));
                }
            }
        });
        let weak = Rc::downgrade(self);
        test.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.run_test();
            }
        });
        let weak = Rc::downgrade(self);
        save.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.save();
            }
        });
        let weak = Rc::downgrade(self);
        close.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.request_close();
            }
        });
    }

    fn connect_window(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(this) = weak.upgrade() {
                this.request_close();
            }
            glib::Propagation::Stop
        });
        // Ctrl+S saves from anywhere in the window.
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            if state.contains(gdk::ModifierType::CONTROL_MASK)
                && (key == gdk::Key::s || key == gdk::Key::S)
            {
                if let Some(this) = weak.upgrade() {
                    this.save();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(keys);
    }

    fn request_close(self: &Rc<Self>) {
        let dirty = self.state.borrow().dirty;
        if !dirty {
            self.window.set_visible(false);
            return;
        }
        let dialog = gtk4::AlertDialog::builder()
            .message("Discard unsaved changes?")
            .detail("This automation has changes that were not saved.")
            .buttons(["Keep Editing", "Discard"])
            .cancel_button(0)
            .default_button(0)
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let (Ok(1), Some(this)) = (res, weak.upgrade()) {
                this.state.borrow_mut().dirty = false;
                this.window.set_visible(false);
            }
        });
    }

    fn zoom_by(self: &Rc<Self>, factor: f64) {
        let (w, h) = (
            f64::from(self.canvas.width()),
            f64::from(self.canvas.height()),
        );
        self.state.borrow_mut().zoom_at(factor, w * 0.5, h * 0.5);
        self.refresh_status();
        self.canvas.queue_draw();
    }

    fn undo(self: &Rc<Self>) {
        let did = self.state.borrow_mut().undo();
        if did {
            self.changed();
            self.schedule_inspector();
        }
    }

    fn redo(self: &Rc<Self>) {
        let did = self.state.borrow_mut().redo();
        if did {
            self.changed();
            self.schedule_inspector();
        }
    }

    fn connect_canvas(self: &Rc<Self>) {
        let this = self.clone();
        self.canvas.set_draw_func(move |_, cr, w, h| {
            let st = this.state.borrow();
            let dark = this.dark.get();
            if dark {
                cr.set_source_rgb(0.08, 0.09, 0.12);
            } else {
                cr.set_source_rgb(0.95, 0.96, 0.98);
            }
            let _ = cr.paint();

            // Subtle dot grid
            let step = (24.0 * st.zoom).max(12.0);
            let ox = st.pan.0.rem_euclid(step);
            let oy = st.pan.1.rem_euclid(step);
            cr.set_source_rgba(0.5, 0.55, 0.65, 0.22);
            let mut gx = ox;
            while gx < f64::from(w) {
                let mut gy = oy;
                while gy < f64::from(h) {
                    cr.arc(gx, gy, 1.1, 0.0, std::f64::consts::TAU);
                    let _ = cr.fill();
                    gy += step;
                }
                gx += step;
            }

            // Links
            for link in st.graph.links() {
                let pts = st.link_geometry(link);
                let s0 = st.graph_to_screen(pts[0]);
                let s1 = st.graph_to_screen(pts[1]);
                let s2 = st.graph_to_screen(pts[2]);
                let s3 = st.graph_to_screen(pts[3]);
                let selected = st.selected_link == Some(link);
                if selected {
                    cr.set_source_rgba(0.95, 0.35, 0.35, 0.95);
                    cr.set_line_width(3.0);
                } else {
                    cr.set_source_rgba(0.38, 0.56, 0.95, 0.85);
                    cr.set_line_width(2.2);
                }
                cr.move_to(s0.0, s0.1);
                cr.curve_to(s1.0, s1.1, s2.0, s2.1, s3.0, s3.1);
                let _ = cr.stroke();
            }

            // Nodes
            let name_lookup = this.lookup_name();
            for node in st.graph.all_nodes() {
                let f = st.graph.frame(node);
                let (x, y) = st.graph_to_screen(Point::new(f.x, f.y));
                let nw = f.width * st.zoom;
                let nh = f.height * st.zoom;
                let (title, sub, color) = match node {
                    NodeId::Trigger => (
                        "Trigger".to_string(),
                        trigger_summary(&st.automation),
                        (0.28, 0.54, 0.96),
                    ),
                    NodeId::Source => (
                        "Source".to_string(),
                        source_label(&st.automation.source),
                        (0.24, 0.68, 0.52),
                    ),
                    NodeId::Step(id) => {
                        if let Some(step_obj) = st.graph.step(id) {
                            let (t, s) = step_title_and_subtitle(step_obj, &name_lookup);
                            let c = step_obj
                                .action()
                                .map(|a| step_category(a.kind()).color())
                                .unwrap_or((0.46, 0.50, 0.62));
                            (t, s, c)
                        } else {
                            ("Step".to_string(), String::new(), (0.46, 0.50, 0.62))
                        }
                    }
                };
                crate::design_system::rounded_rect_path(cr, x, y, nw, nh, 10.0 * st.zoom);
                if dark {
                    cr.set_source_rgba(0.14, 0.16, 0.21, 0.96);
                } else {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.98);
                }
                let _ = cr.fill_preserve();
                let is_sel = st.selection.contains(&node);
                if is_sel {
                    cr.set_source_rgba(0.24, 0.62, 1.0, 1.0);
                    cr.set_line_width(2.5);
                } else {
                    cr.set_source_rgba(color.0, color.1, color.2, 0.65);
                    cr.set_line_width(1.5);
                }
                let _ = cr.stroke();

                cr.set_font_size((12.5 * st.zoom).max(9.0));
                if dark {
                    cr.set_source_rgba(0.95, 0.96, 0.99, 1.0);
                } else {
                    cr.set_source_rgba(0.10, 0.12, 0.16, 1.0);
                }
                cr.move_to(x + 12.0 * st.zoom, y + 24.0 * st.zoom);
                let _ = cr.show_text(&title);

                cr.set_font_size((10.5 * st.zoom).max(8.0));
                cr.set_source_rgba(0.55, 0.58, 0.66, 1.0);
                cr.move_to(x + 12.0 * st.zoom, y + 42.0 * st.zoom);
                let _ = cr.show_text(&first_line(&sub, 28));
            }
        });

        let drag = gtk4::GestureDrag::new();
        drag.set_button(0);
        {
            let this = self.clone();
            drag.connect_drag_begin(move |gesture, x, y| {
                this.canvas.grab_focus();
                let btn = gesture.current_button();
                let mut st = this.state.borrow_mut();
                st.drag_start = (x, y);
                let g = st.screen_to_graph(x, y);
                if btn == 2 || this.space_down.get() {
                    st.drag = Drag::Pan { start_pan: st.pan };
                } else if let Some((node, port)) = st.hit_out_port(g) {
                    st.drag = Drag::Link {
                        from: node,
                        port,
                        cur: g,
                    };
                } else if let Some(node) = st.hit_node(g) {
                    if !st.selection.contains(&node) {
                        st.selection = vec![node];
                    }
                    let origins = st
                        .selection
                        .iter()
                        .map(|n| (*n, st.graph.position(*n)))
                        .collect();
                    st.drag = Drag::MoveNodes {
                        origins,
                        moved: false,
                    };
                    drop(st);
                    this.schedule_inspector();
                } else {
                    st.selected_link = st.hit_link(g);
                    st.selection.clear();
                    st.drag = Drag::Pan { start_pan: st.pan };
                    drop(st);
                    this.schedule_inspector();
                }
                this.canvas.queue_draw();
            });
        }
        {
            let this = self.clone();
            drag.connect_drag_update(move |_, dx, dy| {
                let mut st = this.state.borrow_mut();
                let zoom = st.zoom;
                let link_pt = st.screen_to_graph(st.drag_start.0 + dx, st.drag_start.1 + dy);
                let mut move_pairs: Option<Vec<(NodeId, Point)>> = None;
                let mut new_pan: Option<(f64, f64)> = None;
                match &mut st.drag {
                    Drag::Pan { start_pan } => {
                        new_pan = Some((start_pan.0 + dx, start_pan.1 + dy));
                    }
                    Drag::MoveNodes { origins, moved } => {
                        if dx.hypot(dy) > 2.0 {
                            *moved = true;
                        }
                        move_pairs = Some(origins.clone());
                    }
                    Drag::Link { cur, .. } => {
                        *cur = link_pt;
                    }
                    Drag::None => {}
                }
                if let Some(p) = new_pan {
                    st.pan = p;
                }
                if let Some(pairs) = move_pairs {
                    let gdx = dx / zoom;
                    let gdy = dy / zoom;
                    for (node, orig) in pairs {
                        st.graph
                            .positions
                            .insert(node, Point::new(orig.x + gdx, orig.y + gdy));
                    }
                    st.dirty = true;
                }
                this.canvas.queue_draw();
            });
        }
        {
            let this = self.clone();
            drag.connect_drag_end(move |_, dx, dy| {
                let mut need_changed = false;
                {
                    let mut st = this.state.borrow_mut();
                    let cur_drag = std::mem::replace(&mut st.drag, Drag::None);
                    match cur_drag {
                        Drag::MoveNodes { moved: true, .. } => {
                            st.dirty = true;
                            need_changed = true;
                        }
                        Drag::Link { from, cur, .. } => {
                            if let Some(target) = st.hit_node(cur)
                                && target != from
                            {
                                let _ = st.graph.connect(from, target);
                                st.dirty = true;
                                need_changed = true;
                            }
                        }
                        _ => {
                            let _ = (dx, dy);
                        }
                    }
                }
                if need_changed {
                    this.changed();
                }
                this.canvas.queue_draw();
            });
        }
        self.canvas.add_controller(drag);

        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
        {
            let this = self.clone();
            scroll.connect_scroll(move |_, _, dy| {
                let factor = if dy < 0.0 { 1.1 } else { 1.0 / 1.1 };
                this.zoom_by(factor);
                glib::Propagation::Stop
            });
        }
        self.canvas.add_controller(scroll);
    }

    fn rebuild_inspector(self: &Rc<Self>) {
        clear_children(&self.inspector_box);
        let st = self.state.borrow();
        let Some(sel) = st.selected_single() else {
            let lbl = gtk4::Label::new(Some("Select a node on the canvas to inspect."));
            lbl.add_css_class("snapshotty-muted");
            lbl.set_wrap(true);
            lbl.set_xalign(0.0);
            self.inspector_box.append(&lbl);
            return;
        };
        let name_lookup = self.lookup_name();
        match sel {
            NodeId::Trigger => {
                let h = gtk4::Label::new(Some("Trigger"));
                h.add_css_class("snapshotty-section-heading");
                let info = gtk4::Label::new(Some(&trigger_summary(&st.automation)));
                info.set_wrap(true);
                info.set_xalign(0.0);
                self.inspector_box.append(&h);
                self.inspector_box.append(&info);
            }
            NodeId::Source => {
                let h = gtk4::Label::new(Some("Source"));
                h.add_css_class("snapshotty-section-heading");
                let info = gtk4::Label::new(Some(&source_label(&st.automation.source)));
                info.set_wrap(true);
                info.set_xalign(0.0);
                self.inspector_box.append(&h);
                self.inspector_box.append(&info);
            }
            NodeId::Step(id) => {
                if let Some(step) = st.graph.step(id).cloned() {
                    let (t, s) = step_title_and_subtitle(&step, &name_lookup);
                    let h = gtk4::Label::new(Some(&t));
                    h.add_css_class("snapshotty-section-heading");
                    let info = gtk4::Label::new(Some(&s));
                    info.set_wrap(true);
                    info.set_xalign(0.0);
                    let del = gtk4::Button::with_label("Delete Step");
                    del.add_css_class("destructive-action");
                    let this = self.clone();
                    del.connect_clicked(move |_| {
                        {
                            let mut st_m = this.state.borrow_mut();
                            st_m.push_undo();
                            st_m.graph.delete(id);
                            st_m.selection.clear();
                            st_m.dirty = true;
                        }
                        this.changed();
                        this.schedule_inspector();
                    });
                    self.inspector_box.append(&h);
                    self.inspector_box.append(&info);
                    if let Some(AutomationStepAction::Convert(cfg)) = step.action() {
                        self.inspector_box
                            .append(&self.optimize_preset_picker(&step, cfg));
                    }
                    self.inspector_box.append(&del);
                }
            }
        }
    }

    /// "Use preset" for a Convert step: a named optimize preset, or the step's own settings.
    fn optimize_preset_picker(
        self: &Rc<Self>,
        step: &AutomationStep,
        cfg: &AutomationConvertConfig,
    ) -> gtk4::Box {
        let row = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let caption = gtk4::Label::new(Some("Optimize preset"));
        caption.set_xalign(0.0);
        caption.add_css_class("snapshotty-muted");
        let mut labels: Vec<&str> = vec!["Custom (this step's own settings)"];
        labels.extend(snapshotty_media::OPTIMIZE_PRESETS.iter().map(|p| p.label));
        let dropdown = gtk4::DropDown::from_strings(&labels);
        let selected = cfg
            .optimize_preset
            .as_deref()
            .and_then(|name| {
                snapshotty_media::OPTIMIZE_PRESETS
                    .iter()
                    .position(|p| p.key == name)
            })
            .map_or(0, |i| i + 1);
        dropdown.set_selected(selected as u32);

        let this = self.clone();
        let step_id = step.id;
        dropdown.connect_selected_notify(move |d| {
            let choice = d.selected() as usize;
            let name = choice
                .checked_sub(1)
                .and_then(|i| snapshotty_media::OPTIMIZE_PRESETS.get(i))
                .map(|p| p.key.to_string());
            {
                let mut st = this.state.borrow_mut();
                let Some(mut updated) = st.graph.step(step_id).cloned() else {
                    return;
                };
                let AutomationStepContent::Action(AutomationStepAction::Convert(cfg)) =
                    &mut updated.content
                else {
                    return;
                };
                if cfg.optimize_preset == name {
                    return;
                }
                cfg.optimize_preset = name;
                st.push_undo();
                st.graph.update(updated);
                st.dirty = true;
            }
            this.changed();
        });
        row.append(&caption);
        row.append(&dropdown);
        row
    }

    fn run_test(self: &Rc<Self>) {
        let lookup_name = self.lookup_name();
        let report = {
            let mut st = self.state.borrow_mut();
            let lookup = self.lookup_automation();
            st.revalidate(&lookup);
            dry_run_report(&st.automation, &st.issues, &st.graph, &lookup_name)
        };
        let win = gtk4::Window::builder()
            .transient_for(&self.window)
            .title("Automation Dry-Run Report")
            .default_width(520)
            .default_height(380)
            .modal(true)
            .build();
        let tv = gtk4::TextView::new();
        tv.set_editable(false);
        tv.set_monospace(true);
        tv.buffer().set_text(&report);
        let scroller = gtk4::ScrolledWindow::builder().child(&tv).build();
        win.set_child(Some(&scroller));
        win.present();
    }

    fn save(self: &Rc<Self>) {
        let (automation, is_new) = {
            let mut st = self.state.borrow_mut();
            let name = self.name_entry.text().to_string();
            if !name.trim().is_empty() {
                st.automation.name = name;
            }
            st.automation.enabled = self.enabled_switch.is_active();
            st.automation = st.graph.applied_to(&st.automation);
            (st.automation.clone(), st.is_new)
        };
        let ok = if let Ok(mut store) = self.ctx.automations.write() {
            if is_new {
                store.add(automation)
            } else {
                store.update(automation);
                true
            }
        } else {
            false
        };
        if ok {
            self.ctx.sync_config_toml();
            {
                let mut st = self.state.borrow_mut();
                st.is_new = false;
                st.dirty = false;
            }
            self.show_toast("Automation saved");
        } else {
            self.show_toast("Could not save automation (check automation limit)");
        }
    }
}
