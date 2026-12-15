//! Built-in translation with the user's consent for the public service.
//!
//! Without a local engine the built-in translator would send the recognized text to a third-party web
//! service. Text from screenshots can be sensitive, so that only happens after the user agreed. The
//! consent is stored with the other remote-AI consents (revocable in Settings → AI).

use crate::blocking_dialog::choose_blocking;
use crate::state::AppContext;
use snapshotty_agent::ConsentScope;
use snapshotty_config::CustomOcrModel;
use snapshotty_media::{
    MediaError, PUBLIC_SERVICE_HOST, PublicFallback, TranslationEngineResolver,
    TranslationEngineSelection, TranslationResult,
};
use std::time::Duration;

/// Consent key for the public translation service.
pub const PUBLIC_TRANSLATION_CONSENT_ID: &str =
    "translate:public@https:api.mymemory.translated.net";

/// How long the consent question may stay open before it counts as declined.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(120);

fn consented(ctx: &AppContext) -> bool {
    ctx.agent_consent
        .read()
        .is_ok_and(|c| c.is_id_consented(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation))
}

fn remember_consent(ctx: &AppContext) {
    let updated = match ctx.agent_consent.write() {
        Ok(mut guard) => {
            guard.grant_id(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation);
            guard.clone()
        }
        Err(_) => return,
    };
    ctx.update_preferences(|p| updated.apply_to_preferences(&mut p.annotate));
}

/// Text of the consent question.
pub fn consent_detail() -> String {
    format!(
        "No local translation engine is installed (argos-translate, translate-shell or \
         LibreTranslate), so translating would send the recognized text to {PUBLIC_SERVICE_HOST}, \
         a third-party service.\n\nInstall a local engine to keep text on this device."
    )
}

/// Translates `text`. Call from a worker thread: when the built-in engine needs the public service
/// and `interactive`, the user is asked once; otherwise it fails with an explanation.
pub fn translate_text(
    ctx: &AppContext,
    text: &str,
    target: &str,
    engine: &TranslationEngineSelection,
    models: &[CustomOcrModel],
    api_key: Option<&str>,
    interactive: bool,
) -> Result<TranslationResult, String> {
    let policy = if consented(ctx) {
        PublicFallback::Allowed
    } else {
        PublicFallback::Denied
    };
    match TranslationEngineResolver::translate_text_with(
        text, target, engine, models, api_key, policy,
    ) {
        Err(MediaError::PublicTranslationNotAllowed) if interactive => {
            let allowed = choose_blocking(
                "Send text to a public translation service?",
                &consent_detail(),
                &["Allow".to_string()],
                "Don't Send",
                CONSENT_TIMEOUT,
            )
            .is_some();
            if !allowed {
                return Err(MediaError::PublicTranslationNotAllowed.to_string());
            }
            remember_consent(ctx);
            TranslationEngineResolver::translate_text_with(
                text,
                target,
                engine,
                models,
                api_key,
                PublicFallback::Allowed,
            )
            .map_err(|e| e.to_string())
        }
        other => other.map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_question_names_the_service_and_the_local_alternative() {
        let detail = consent_detail();
        assert!(detail.contains("api.mymemory.translated.net"), "{detail}");
        assert!(detail.contains("argos-translate"), "{detail}");
        assert!(PUBLIC_TRANSLATION_CONSENT_ID.contains("mymemory"));
    }

    #[test]
    fn consent_is_recorded_in_the_revocable_consent_store() {
        let mut consent = snapshotty_agent::AgentRemoteConsent::default();
        assert!(!consent.is_id_consented(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation));
        consent.grant_id(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation);
        assert!(consent.is_id_consented(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation));
        // It survives the round trip through preferences, like AI consents.
        let mut prefs = snapshotty_config::AnnotatePreferences::default();
        consent.apply_to_preferences(&mut prefs);
        let restored = snapshotty_agent::AgentRemoteConsent::from_preferences(&prefs);
        assert!(restored.is_id_consented(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation));
        // And "Clear Consents" in Settings revokes it.
        prefs.ai_consented_providers.clear();
        let cleared = snapshotty_agent::AgentRemoteConsent::from_preferences(&prefs);
        assert!(!cleared.is_id_consented(PUBLIC_TRANSLATION_CONSENT_ID, ConsentScope::Automation));
    }
}
