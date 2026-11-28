use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use snapshotty_config::CustomOcrModel;
use uuid::Uuid;

use crate::error::{MediaError, MediaResult};
use crate::ocr::OpenAiEndpoint;

/// Supported BCP-47 translation languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TranslationLanguage {
    pub identifier: &'static str,
    pub english_name: &'static str,
}

impl TranslationLanguage {
    pub const ALL: &'static [Self] = &[
        Self {
            identifier: "ar",
            english_name: "Arabic",
        },
        Self {
            identifier: "de",
            english_name: "German",
        },
        Self {
            identifier: "en",
            english_name: "English",
        },
        Self {
            identifier: "es",
            english_name: "Spanish",
        },
        Self {
            identifier: "fr",
            english_name: "French",
        },
        Self {
            identifier: "hi",
            english_name: "Hindi",
        },
        Self {
            identifier: "id",
            english_name: "Indonesian",
        },
        Self {
            identifier: "it",
            english_name: "Italian",
        },
        Self {
            identifier: "ja",
            english_name: "Japanese",
        },
        Self {
            identifier: "ko",
            english_name: "Korean",
        },
        Self {
            identifier: "nl",
            english_name: "Dutch",
        },
        Self {
            identifier: "pl",
            english_name: "Polish",
        },
        Self {
            identifier: "pt",
            english_name: "Portuguese",
        },
        Self {
            identifier: "ru",
            english_name: "Russian",
        },
        Self {
            identifier: "th",
            english_name: "Thai",
        },
        Self {
            identifier: "tr",
            english_name: "Turkish",
        },
        Self {
            identifier: "uk",
            english_name: "Ukrainian",
        },
        Self {
            identifier: "vi",
            english_name: "Vietnamese",
        },
        Self {
            identifier: "zh-Hans",
            english_name: "Chinese (Simplified)",
        },
        Self {
            identifier: "zh-Hant",
            english_name: "Chinese (Traditional)",
        },
    ];

    pub fn from_identifier(identifier: &str) -> Option<&'static Self> {
        let trimmed = identifier.trim();
        if trimmed.is_empty() {
            return None;
        }
        Self::ALL
            .iter()
            .find(|lang| lang.identifier.eq_ignore_ascii_case(trimmed))
    }

    pub fn display_english_name(identifier: &str) -> &str {
        Self::from_identifier(identifier)
            .map(|l| l.english_name)
            .unwrap_or(identifier)
    }
}

/// Persisted translation engine selection (`"builtin"` or `"custom:<uuid>"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranslationEngineSelection {
    Builtin,
    Custom(Uuid),
}

impl TranslationEngineSelection {
    pub fn from_persisted(raw: &str) -> Self {
        let trimmed = raw.trim();
        if let Some(id_str) = trimmed.strip_prefix("custom:")
            && let Ok(id) = Uuid::parse_str(id_str)
        {
            return Self::Custom(id);
        }
        Self::Builtin
    }

    pub fn persisted_value(&self) -> String {
        match self {
            Self::Builtin => "builtin".to_string(),
            Self::Custom(id) => format!("custom:{id}"),
        }
    }
}

/// Splits OCR text into translatable non-empty lines and rebuilds the exact
/// original line and paragraph layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationTextSegments {
    pub lines: Vec<String>,
}

impl TranslationTextSegments {
    pub fn new(text: &str) -> Self {
        let normalized = text.replace("\r\n", "\n");
        let lines = normalized.split('\n').map(str::to_string).collect();
        Self { lines }
    }

    pub fn translatable_indices(&self) -> Vec<usize> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| (!line.trim().is_empty()).then_some(idx))
            .collect()
    }

    pub fn translatable_texts(&self) -> Vec<String> {
        self.translatable_indices()
            .into_iter()
            .map(|idx| self.lines[idx].trim().to_string())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.translatable_indices().is_empty()
    }

    pub fn rebuilt(&self, translations: &[String]) -> String {
        let mut output = self.lines.clone();
        for (pos, line_idx) in self.translatable_indices().into_iter().enumerate() {
            if let Some(translated) = translations.get(pos) {
                output[line_idx] = translated.clone();
            }
        }
        output.join("\n")
    }
}

/// Result of translating OCR text or segments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationResult {
    pub translated_text: String,
    pub detected_source_lang: Option<String>,
    pub engine_label: String,
}

/// Translates single text payloads via an OpenAI-compatible chat-completions endpoint.
pub struct RemoteTranslationProvider<'a> {
    pub model: &'a CustomOcrModel,
    pub api_key: Option<&'a str>,
    pub timeout_secs: u64,
}

impl<'a> RemoteTranslationProvider<'a> {
    pub fn new(model: &'a CustomOcrModel, api_key: Option<&'a str>) -> Self {
        Self {
            model,
            api_key,
            timeout_secs: 60,
        }
    }

    pub fn prompt(text: &str, target_lang: &str) -> String {
        let lang_name = TranslationLanguage::display_english_name(target_lang);
        format!(
            "Translate the text between <text> tags into {lang_name} ({target_lang}). \
             Keep the original line breaks and paragraph structure. \
             Output only the translation, with no explanation, no quotes, and no tags.\n\n\
             <text>\n{text}\n</text>"
        )
    }

    pub fn translate(&self, text: &str, target_lang: &str) -> MediaResult<String> {
        let endpoint =
            OpenAiEndpoint::endpoint_url(&self.model.base_url).ok_or(MediaError::InvalidBaseUrl)?;
        let body = serde_json::json!({
            "model": self.model.model_identifier,
            "messages": [{
                "role": "user",
                "content": Self::prompt(text, target_lang)
            }]
        });
        let content = OpenAiEndpoint::complete(&endpoint, self.api_key, &body, self.timeout_secs)?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(MediaError::InvalidResponse(
                "empty remote translation response".to_string(),
            ));
        }
        Ok(trimmed.to_string())
    }
}

/// Output of batch block translation preserving per-block correspondence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockTranslationOutput {
    pub texts: Vec<Option<String>>,
    pub source_language_identifier: Option<String>,
}

/// Translates blocks through a custom OpenAI-compatible endpoint in chunks of
/// `<= 40` JSON items (`{"items":[{"id":0,"text":"..."}]}`).
pub struct RemoteBlockTranslator<'a> {
    pub model: &'a CustomOcrModel,
    pub api_key: Option<&'a str>,
    pub timeout_secs: u64,
}

impl<'a> RemoteBlockTranslator<'a> {
    pub const MAX_BLOCKS_PER_REQUEST: usize = 40;

    pub fn new(model: &'a CustomOcrModel, api_key: Option<&'a str>) -> Self {
        Self {
            model,
            api_key,
            timeout_secs: 90,
        }
    }

    pub fn prompt(blocks: &[String], target_lang: &str) -> String {
        let items: Vec<serde_json::Value> = blocks
            .iter()
            .enumerate()
            .map(|(id, text)| serde_json::json!({ "id": id, "text": text }))
            .collect();
        let json = serde_json::to_string(&serde_json::json!({ "items": items }))
            .unwrap_or_else(|_| "{\"items\":[]}".to_string());
        let lang_name = TranslationLanguage::display_english_name(target_lang);
        format!(
            "Translate each item's \"text\" into {lang_name} ({target_lang}). \
             The items are separate pieces of text from one screenshot (labels, buttons, paragraphs). \
             Keep each item's line breaks. Keep numbers, URLs, code, product names and placeholders unchanged. \
             Reply with JSON only, in exactly this shape and with the same ids: \
             {{\"items\":[{{\"id\":0,\"text\":\"...\"}}]}}\n\n{json}"
        )
    }

    pub fn parse(content: &str, count: usize) -> Vec<Option<String>> {
        let mut texts = vec![None; count];
        let json_slice = Self::extract_json(content);
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json_slice) else {
            return texts;
        };

        let items = if let Some(arr) = value.get("items").and_then(|v| v.as_array()) {
            arr
        } else if let Some(arr) = value.as_array() {
            arr
        } else {
            return texts;
        };

        for item in items {
            let Some(raw_text) = item.get("text").and_then(|v| v.as_str()) else {
                continue;
            };
            let id = if let Some(num) = item.get("id").and_then(|v| v.as_u64()) {
                num as usize
            } else if let Some(s) = item.get("id").and_then(|v| v.as_str()) {
                let Ok(parsed) = s.trim().parse::<usize>() else {
                    continue;
                };
                parsed
            } else {
                continue;
            };

            if id < count {
                let trimmed = raw_text.trim();
                texts[id] = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }
        texts
    }

    pub fn translate(
        &self,
        blocks: &[String],
        target_lang: &str,
    ) -> MediaResult<BlockTranslationOutput> {
        let endpoint =
            OpenAiEndpoint::endpoint_url(&self.model.base_url).ok_or(MediaError::InvalidBaseUrl)?;
        let mut texts = vec![None; blocks.len()];
        let mut first_error: Option<MediaError> = None;
        let mut translated_any = false;

        for (chunk_idx, chunk) in blocks.chunks(Self::MAX_BLOCKS_PER_REQUEST).enumerate() {
            let start = chunk_idx * Self::MAX_BLOCKS_PER_REQUEST;
            let body = serde_json::json!({
                "model": self.model.model_identifier,
                "messages": [{
                    "role": "user",
                    "content": Self::prompt(chunk, target_lang)
                }]
            });
            match OpenAiEndpoint::complete(&endpoint, self.api_key, &body, self.timeout_secs) {
                Ok(content) => {
                    let parsed = Self::parse(&content, chunk.len());
                    for (offset, item) in parsed.into_iter().enumerate() {
                        if item.is_some() {
                            texts[start + offset] = item;
                            translated_any = true;
                        }
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if !translated_any && let Some(err) = first_error {
            return Err(err);
        }

        Ok(BlockTranslationOutput {
            texts,
            source_language_identifier: None,
        })
    }

    fn extract_json(content: &str) -> &str {
        let trimmed = content.trim();
        let Some(start) = trimmed.find(['{', '[']) else {
            return trimmed;
        };
        let closer = if trimmed.as_bytes()[start] == b'{' {
            '}'
        } else {
            ']'
        };
        let Some(end) = trimmed.rfind(closer) else {
            return trimmed;
        };
        if end > start {
            &trimmed[start..=end]
        } else {
            trimmed
        }
    }
}

/// Resolves and runs line-by-line or paragraph-preserving translation.
///
/// Builtin Linux path: checks local `argos-translate`, `trans`, or LibreTranslate
/// on `127.0.0.1:5000` first, then falls back to public Lingva / MyMemory HTTPS APIs.
/// Never silently falls back from `Builtin` to a custom OpenAI endpoint.
pub struct TranslationEngineResolver;

impl TranslationEngineResolver {
    pub fn translate_lines(
        lines: &[String],
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
    ) -> MediaResult<Vec<String>> {
        if lines.is_empty() {
            return Ok(Vec::new());
        }

        match engine {
            TranslationEngineSelection::Custom(model_id) => {
                let model = custom_models
                    .iter()
                    .find(|m| &m.id == model_id)
                    .ok_or_else(|| MediaError::CustomModelNotFound(model_id.to_string()))?;
                let translator = RemoteBlockTranslator::new(model, api_key);
                let out = translator.translate(lines, target_lang)?;
                Ok(lines
                    .iter()
                    .zip(out.texts)
                    .map(|(orig, tr)| tr.unwrap_or_else(|| orig.clone()))
                    .collect())
            }
            TranslationEngineSelection::Builtin => {
                // Strictly Builtin local/public backends; never consult `custom_models`.
                Self::translate_lines_builtin(lines, target_lang)
            }
        }
    }

    pub fn translate_text(
        text: &str,
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
    ) -> MediaResult<TranslationResult> {
        let segments = TranslationTextSegments::new(text);
        if segments.is_empty() {
            return Ok(TranslationResult {
                translated_text: text.to_string(),
                detected_source_lang: None,
                engine_label: match engine {
                    TranslationEngineSelection::Builtin => "builtin".to_string(),
                    TranslationEngineSelection::Custom(id) => format!("custom:{id}"),
                },
            });
        }

        let input_lines = segments.translatable_texts();
        let translated_lines =
            Self::translate_lines(&input_lines, target_lang, engine, custom_models, api_key)?;
        let rebuilt = segments.rebuilt(&translated_lines);
        let engine_label = match engine {
            TranslationEngineSelection::Builtin => "builtin".to_string(),
            TranslationEngineSelection::Custom(id) => custom_models
                .iter()
                .find(|m| &m.id == id)
                .map(|m| m.name.clone())
                .unwrap_or_else(|| format!("custom:{id}")),
        };

        Ok(TranslationResult {
            translated_text: rebuilt,
            detected_source_lang: None,
            engine_label,
        })
    }

    fn translate_lines_builtin(lines: &[String], target_lang: &str) -> MediaResult<Vec<String>> {
        let normalized_target = normalize_target_lang(target_lang);
        let mut results = Vec::with_capacity(lines.len());

        // Check local backends first: LibreTranslate (127.0.0.1:5000), trans, argos-translate
        let use_libretranslate = probe_local_libretranslate();
        let has_trans = command_exists("trans");
        let has_argos = command_exists("argos-translate");

        for line in lines {
            if line.trim().is_empty() {
                results.push(line.clone());
                continue;
            }
            if use_libretranslate
                && let Ok(tr) = translate_via_libretranslate(line, &normalized_target)
            {
                results.push(tr);
                continue;
            }
            if has_trans && let Ok(tr) = translate_via_trans_cli(line, &normalized_target) {
                results.push(tr);
                continue;
            }
            if has_argos && let Ok(tr) = translate_via_argos_cli(line, &normalized_target) {
                results.push(tr);
                continue;
            }
            let tr = translate_via_public_https(line, &normalized_target)?;
            results.push(tr);
        }

        Ok(results)
    }
}

fn normalize_target_lang(target: &str) -> String {
    let trimmed = target.trim();
    if trimmed.eq_ignore_ascii_case("zh-Hans") {
        "zh".to_string()
    } else if trimmed.eq_ignore_ascii_case("zh-Hant") {
        "zh-TW".to_string()
    } else {
        trimmed.to_string()
    }
}

fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn probe_local_libretranslate() -> bool {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(250))
        .timeout_read(Duration::from_millis(400))
        .build();
    agent.get("http://127.0.0.1:5000/languages").call().is_ok()
}

fn translate_via_libretranslate(text: &str, target: &str) -> MediaResult<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(2))
        .timeout_read(Duration::from_secs(15))
        .build();
    let resp = agent
        .post("http://127.0.0.1:5000/translate")
        .set("Content-Type", "application/json")
        .send_json(serde_json::json!({
            "q": text,
            "source": "auto",
            "target": target,
            "format": "text"
        }))
        .map_err(|e| MediaError::TranslationFailed(e.to_string()))?;
    let val: serde_json::Value = resp
        .into_json()
        .map_err(|e| MediaError::InvalidResponse(e.to_string()))?;
    val.get("translatedText")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaError::InvalidResponse("missing translatedText".to_string()))
}

fn translate_via_trans_cli(text: &str, target: &str) -> MediaResult<String> {
    let out = Command::new("trans")
        .arg("-b")
        .arg(format!(":{target}"))
        .arg(text)
        .output()?;
    if !out.status.success() {
        return Err(MediaError::TranslationFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let translated = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if translated.is_empty() {
        Err(MediaError::TranslationFailed(
            "empty output from trans".to_string(),
        ))
    } else {
        Ok(translated)
    }
}

fn translate_via_argos_cli(text: &str, target: &str) -> MediaResult<String> {
    let src = if target.eq_ignore_ascii_case("en") {
        "auto"
    } else {
        "en"
    };
    let out = Command::new("argos-translate")
        .arg("--from-lang")
        .arg(src)
        .arg("--to-lang")
        .arg(target)
        .arg(text)
        .output()?;
    if !out.status.success() {
        return Err(MediaError::TranslationFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let translated = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if translated.is_empty() {
        Err(MediaError::TranslationFailed(
            "empty output from argos-translate".to_string(),
        ))
    } else {
        Ok(translated)
    }
}

fn translate_via_public_https(text: &str, target: &str) -> MediaResult<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .build();
    let encoded = percent_encode_component(text);
    let target_enc = percent_encode_component(target);

    // 1. Lingva public HTTPS API
    let lingva_url = format!("https://lingva.ml/api/v1/auto/{target_enc}/{encoded}");
    if let Ok(resp) = agent.get(&lingva_url).call()
        && let Ok(val) = resp.into_json::<serde_json::Value>()
        && let Some(tr) = val.get("translation").and_then(|v| v.as_str())
    {
        let trimmed = tr.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    // 2. MyMemory public HTTPS API
    let source_hint = if target.eq_ignore_ascii_case("en") {
        "es"
    } else {
        "en"
    };
    let mymemory_url = format!(
        "https://api.mymemory.translated.net/get?q={encoded}&langpair={source_hint}|{target_enc}"
    );
    match agent.get(&mymemory_url).call() {
        Ok(resp) => {
            let val: serde_json::Value = resp
                .into_json()
                .map_err(|e| MediaError::InvalidResponse(e.to_string()))?;
            if let Some(tr) = val
                .get("responseData")
                .and_then(|d| d.get("translatedText"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Ok(tr.to_string());
            }
            Err(MediaError::InvalidResponse(
                "missing MyMemory translatedText".to_string(),
            ))
        }
        Err(ureq::Error::Status(status, resp)) => Err(MediaError::HttpStatus {
            status,
            body: resp.into_string().unwrap_or_default(),
        }),
        Err(ureq::Error::Transport(t)) => Err(MediaError::Unreachable(t.to_string())),
    }
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
