//! AI Describe with real remote-provider consent.
//!
//! Both the Annotate "AI" button and the automation "AI Describe" step send a screenshot to a model
//! that may be remote. This module is the single place that resolves the provider, enforces the
//! "attach image payload" preference, asks the user for consent (on the GTK main thread), and
//! persists a grant only after the user actually accepted.

use crate::state::AppContext;
use gtk4::glib;
use image::RgbaImage;
use snapshotty_agent::{
    AgentProviderResolver, AgentProviderSelection, AgentRemoteConsent, AiDescribeError,
    AiDescribeRunner, ConsentPromptCopy,
};
use snapshotty_config::AnnotatePreferences;
use std::sync::mpsc;
use std::time::Duration;

/// How long a consent prompt may stay open before it counts as declined.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(120);

/// Why AI Describe cannot send the image, when the user switched image payloads off.
pub fn image_payload_blocker(prefs: &AnnotatePreferences) -> Option<&'static str> {
    (!prefs.ai_send_image).then_some(
        "AI Describe has to send the image to the model. Turn on \"Attach image payload to AI \
         prompts\" in Settings → AI to use it.",
    )
}

/// Message for a failed describe run; adds the way out when consent is missing.
pub fn describe_error_message(err: &AiDescribeError) -> String {
    match err {
        AiDescribeError::ConsentRequired { .. } => format!(
            "{err} Run AI Describe once from the Annotate editor, or from a hotkey, and allow it \
             when asked."
        ),
        other => other.to_string(),
    }
}

/// Shows `copy` in a modal dialog and reports the answer through `answer`. Main thread only.
fn present_consent_dialog(copy: &ConsentPromptCopy, answer: impl FnOnce(bool) + 'static) {
    let dialog = gtk4::AlertDialog::builder()
        .modal(true)
        .message(copy.title.as_str())
        .detail(copy.message.as_str())
        .buttons(["Don't Send", "Allow"])
        .cancel_button(0)
        .default_button(0)
        .build();
    dialog.choose(
        gtk4::Window::NONE,
        gtk4::gio::Cancellable::NONE,
        move |res| answer(matches!(res, Ok(1))),
    );
}

/// Asks for consent from a worker thread: the dialog is shown on the main loop and the worker waits
/// for the answer. Declines when nobody answers in time or when called on the main thread itself
/// (which would deadlock).
pub fn ask_consent_blocking(copy: &ConsentPromptCopy) -> bool {
    let context = glib::MainContext::default();
    if context.is_owner() {
        return false;
    }
    let (tx, rx) = mpsc::channel();
    let copy = copy.clone();
    context.invoke(move || {
        present_consent_dialog(&copy, move |ok| {
            let _ = tx.send(ok);
        });
    });
    rx.recv_timeout(CONSENT_TIMEOUT).unwrap_or(false)
}

/// Describes `image` with the provider chosen by `selection`.
///
/// `interactive` runs may ask the user for consent; non-interactive runs (links, event triggers,
/// scripts) fail until consent was granted earlier. Call from a worker thread.
pub fn describe_image(
    ctx: &AppContext,
    image: &RgbaImage,
    prompt: &str,
    selection: &AgentProviderSelection,
    interactive: bool,
) -> Result<String, String> {
    let prefs = ctx.prefs();
    if let Some(reason) = image_payload_blocker(&prefs.annotate) {
        return Err(reason.to_string());
    }
    let provider = AgentProviderResolver::resolve(
        selection,
        &prefs.annotate,
        &prefs.ocr_translate.ocr_custom_models,
        |id| {
            ctx.secrets
                .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                .ok()
                .flatten()
        },
        &ctx.agent_bridge,
        &ctx.paths,
        &ctx.endpoint_caps,
        None,
    )
    .map_err(|e| e.to_string())?;

    let runner = AiDescribeRunner::new();
    let before: AgentRemoteConsent = ctx
        .agent_consent
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let mut consent = before.clone();
    let result = if interactive {
        runner.run_interactive(&*provider, image, prompt, &mut consent, |_, copy| {
            ask_consent_blocking(copy)
        })
    } else {
        runner.run_non_interactive(&*provider, image, prompt, &consent)
    };

    // Only an accepted prompt changes the consent; a declined or failed run leaves it untouched.
    if consent != before {
        if let Ok(mut guard) = ctx.agent_consent.write() {
            *guard = consent.clone();
        }
        ctx.update_preferences(|p| consent.apply_to_preferences(&mut p.annotate));
    }
    result.map_err(|e| describe_error_message(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_agent::{AgentRemoteDestination, ConsentScope};

    #[test]
    fn image_payload_switch_blocks_describe_with_a_helpful_message() {
        let mut prefs = AnnotatePreferences::default();
        assert!(image_payload_blocker(&prefs).is_none());
        prefs.ai_send_image = false;
        let msg = image_payload_blocker(&prefs).expect("must block");
        assert!(msg.contains("Settings"));
    }

    #[test]
    fn missing_consent_error_explains_how_to_grant_it() {
        let destination = AgentRemoteDestination {
            id: "endpoint:x@https:api.example.com".into(),
            provider_name: "Example".into(),
            location: "api.example.com".into(),
        };
        let copy = AgentRemoteConsent::prompt_copy(&destination, ConsentScope::Automation, true);
        let err = AiDescribeError::ConsentRequired { destination, copy };
        let msg = describe_error_message(&err);
        assert!(msg.contains("consent is required"), "{msg}");
        assert!(msg.contains("allow it"), "{msg}");
        assert_eq!(
            describe_error_message(&AiDescribeError::ConsentDeclined),
            AiDescribeError::ConsentDeclined.to_string()
        );
    }

    #[test]
    fn consent_prompt_on_the_main_thread_declines_instead_of_deadlocking() {
        // Never initialised as a GTK main loop owner here, but the default context is owned by the
        // test thread that acquires it; the guard must refuse rather than block.
        let owner = glib::MainContext::default();
        let guard = owner.acquire().ok();
        let copy = ConsentPromptCopy {
            title: "t".into(),
            message: "m".into(),
        };
        if guard.is_some() {
            assert!(!ask_consent_blocking(&copy));
        }
    }
}
