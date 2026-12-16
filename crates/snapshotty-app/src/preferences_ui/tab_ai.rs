//! AI, OCR & Translation Settings Tab.

use super::ui_kit::{PromptField, TabEnv, prompt_fields};
use snapshotty_config::CustomOcrModel;
use uuid::Uuid;

pub fn ai(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("ai");
    let page = k.page(
        "AI, OCR & Translate",
        "Configure on-device Tesseract/ONNX models, translation engines, AI endpoints, and CLI agents.",
    );

    let ocr_card = k.card(&page, Some("Text Recognition (OCR) & Translation"));
    k.switch_row(
        &ocr_card,
        "Copy & notify after OCR capture",
        None,
        |p| p.ocr_translate.ocr_success_notification,
        |p, v| p.ocr_translate.ocr_success_notification = v,
    );
    k.switch_row(
        &ocr_card,
        "Offer to open links found in the text",
        Some("After OCR, ask whether to open the first web link that was recognized"),
        |p| p.ocr_translate.ocr_link_detection,
        |p, v| p.ocr_translate.ocr_link_detection = v,
    );
    k.dropdown_row(
        &ocr_card,
        "Language of the text",
        Some("Which installed Tesseract language pack reads the capture; English when unset"),
        OCR_LANGUAGES
            .iter()
            .enumerate()
            .map(|(i, (_, label))| (i, (*label).to_string()))
            .collect(),
        |p| {
            OCR_LANGUAGES
                .iter()
                .position(|(code, _)| {
                    *code == p.ocr_translate.ocr_language.as_deref().unwrap_or("")
                })
                .unwrap_or(0)
        },
        |p, i| {
            p.ocr_translate.ocr_language = OCR_LANGUAGES
                .get(i)
                .map(|(code, _)| *code)
                .filter(|code| !code.is_empty())
                .map(str::to_string);
        },
    );
    k.entry_row(
        &ocr_card,
        "OCR Engine / Model ID",
        Some("builtin or custom:<uuid>"),
        "builtin",
        |p| p.ocr_translate.ocr_selected_model.clone(),
        |p, v| p.ocr_translate.ocr_selected_model = v,
    );
    k.entry_row(
        &ocr_card,
        "Translate Target Language",
        Some("ISO code (e.g. en, es, fr, de, ja, zh-Hans)"),
        "en",
        |p| {
            p.ocr_translate
                .translate_target_language
                .clone()
                .unwrap_or_default()
        },
        |p, v| {
            let trimmed = v.trim().to_string();
            p.ocr_translate.translate_target_language = (!trimmed.is_empty()).then_some(trimmed);
        },
    );

    let agent_card = k.card(&page, Some("AI Agent & CLI Integrations"));
    k.entry_row(
        &agent_card,
        "Default AI Provider",
        Some("automatic, local, cli:claude, cli:codex, or endpoint:<uuid>"),
        "automatic",
        |p| p.annotate.ai_provider.clone(),
        |p, v| p.annotate.ai_provider = v,
    );
    k.switch_row(
        &agent_card,
        "Attach image payload to AI prompts",
        None,
        |p| p.annotate.ai_send_image,
        |p, v| p.annotate.ai_send_image = v,
    );
    k.spin_row(
        &agent_card,
        "AI CLI Timeout (seconds)",
        None,
        30.0,
        600.0,
        15.0,
        0,
        |p| p.annotate.ai_cli_timeout,
        |p, v| p.annotate.ai_cli_timeout = v,
    );

    let k_ep = k.clone();
    let reload = env.reload.clone();
    k.button_row(
        &agent_card,
        "Add Custom OpenAI-Compatible Endpoint",
        Some(&format!(
            "The API key is kept in {}.",
            k.ctx.secrets.active_backend().label()
        )),
        "Add Endpoint…",
        move |_| {
            let win = k_ep.parent_window();
            let k_save = k_ep.clone();
            let reload_c = reload.clone();
            prompt_fields(
                win.as_ref(),
                "Add AI / OCR Endpoint",
                "OpenAI-compatible endpoint settings",
                vec![
                    PromptField::text("Display Name", "OpenAI / Ollama"),
                    PromptField::text("Base URL", "https://api.openai.com/v1"),
                    PromptField::text("Model ID", "gpt-4o-mini"),
                    PromptField::secret("API Key (optional for local Ollama)"),
                ],
                "Save",
                move |vals| {
                    let name = vals[0].trim().to_string();
                    let base_url = vals[1].trim().to_string();
                    let model_id = vals[2].trim().to_string();
                    let secret = vals[3].trim().to_string();
                    if name.is_empty() || base_url.is_empty() || model_id.is_empty() {
                        return Err("Name, Base URL, and Model ID are required.".into());
                    }
                    let id = Uuid::new_v4();
                    if !secret.is_empty() {
                        let _ = k_save.ctx.secrets.set(
                            "snapshotty.ai",
                            &format!("ai_endpoint:{id}"),
                            &secret,
                        );
                    }
                    let model = CustomOcrModel {
                        id,
                        name,
                        base_url,
                        model_identifier: model_id,
                        prompt: None,
                        has_api_key: !secret.is_empty(),
                        created_at: chrono::Utc::now(),
                        updated_at: chrono::Utc::now(),
                    };
                    k_save.save(move |p| {
                        p.ocr_translate.ocr_custom_models.push(model);
                    });
                    reload_c();
                    Ok(())
                },
            );
        },
    );

    let k_consent = k.clone();
    k.button_row(
        &agent_card,
        "Reset Remote AI Privacy Consents",
        Some("Re-prompts before sending captures to remote endpoints"),
        "Clear Consents",
        move |_| {
            if let Ok(mut g) = k_consent.ctx.agent_consent.write() {
                *g = Default::default();
            }
            k_consent.save(|p| p.annotate.ai_consented_providers.clear());
            k_consent.toast_ok("Cleared remote AI consents");
        },
    );

    let endpoints = k.ctx.prefs().ocr_translate.ocr_custom_models.clone();
    if !endpoints.is_empty() {
        let list_card = k.card(&page, Some("Configured Custom Endpoints"));
        for ep in endpoints {
            let k_del = k.clone();
            let reload_c = env.reload.clone();
            let ep_id = ep.id;
            k.button_row(
                &list_card,
                &ep.name,
                Some(&format!(
                    "{} · {} ({ep_id})",
                    ep.model_identifier, ep.base_url
                )),
                "Remove",
                move |_| {
                    k_del.save(|p| p.ocr_translate.ocr_custom_models.retain(|m| m.id != ep_id));
                    let _ = k_del
                        .ctx
                        .secrets
                        .delete("snapshotty.ai", &format!("ai_endpoint:{ep_id}"));
                    reload_c();
                },
            );
        }
    }

    page
}

/// Languages the OCR setting offers (code understood by the media crate, label).
const OCR_LANGUAGES: [(&str, &str); 19] = [
    ("", "English (default)"),
    ("ja", "Japanese"),
    ("zh-Hans", "Chinese (Simplified)"),
    ("zh-Hant", "Chinese (Traditional)"),
    ("ko", "Korean"),
    ("vi", "Vietnamese"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("nl", "Dutch"),
    ("pl", "Polish"),
    ("ru", "Russian"),
    ("uk", "Ukrainian"),
    ("tr", "Turkish"),
    ("ar", "Arabic"),
    ("hi", "Hindi"),
    ("th", "Thai"),
];
