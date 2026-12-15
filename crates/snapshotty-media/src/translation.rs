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

/// Whether the built-in engine may send text to a public web service when no local engine exists.
/// Text from screenshots can be sensitive, so the default is [`PublicFallback::Denied`]: callers
/// must opt in after the user agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PublicFallback {
    #[default]
    Denied,
    Allowed,
}

/// Host of the public translation service used as the built-in engine's last resort.
pub const PUBLIC_SERVICE_HOST: &str = "api.mymemory.translated.net";

/// Largest text (in characters) one request to the public service may carry.
const PUBLIC_MAX_CHARS: usize = 450;

/// Resolves and runs line-by-line or paragraph-preserving translation.
///
/// Builtin Linux path: checks local `argos-translate`, `trans`, or LibreTranslate on
/// `127.0.0.1:5000` first. Only when none exists and the caller passed
/// [`PublicFallback::Allowed`] does it use the public MyMemory HTTPS API.
/// Never silently falls back from `Builtin` to a custom OpenAI endpoint.
pub struct TranslationEngineResolver;

impl TranslationEngineResolver {
    /// Translates with the public fallback denied.
    pub fn translate_lines(
        lines: &[String],
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
    ) -> MediaResult<Vec<String>> {
        Self::translate_lines_with(
            lines,
            target_lang,
            engine,
            custom_models,
            api_key,
            PublicFallback::Denied,
        )
    }

    pub fn translate_lines_with(
        lines: &[String],
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
        public: PublicFallback,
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
                Self::translate_lines_builtin(lines, target_lang, public)
            }
        }
    }

    /// Translates with the public fallback denied.
    pub fn translate_text(
        text: &str,
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
    ) -> MediaResult<TranslationResult> {
        Self::translate_text_with(
            text,
            target_lang,
            engine,
            custom_models,
            api_key,
            PublicFallback::Denied,
        )
    }

    pub fn translate_text_with(
        text: &str,
        target_lang: &str,
        engine: &TranslationEngineSelection,
        custom_models: &[CustomOcrModel],
        api_key: Option<&str>,
        public: PublicFallback,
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
        let translated_lines = Self::translate_lines_with(
            &input_lines,
            target_lang,
            engine,
            custom_models,
            api_key,
            public,
        )?;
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

    fn translate_lines_builtin(
        lines: &[String],
        target_lang: &str,
        public: PublicFallback,
    ) -> MediaResult<Vec<String>> {
        let normalized_target = normalize_target_lang(target_lang);

        // Check local backends first: LibreTranslate (127.0.0.1:5000), trans, argos-translate
        let use_libretranslate = probe_local_libretranslate();
        let has_trans = command_exists("trans");
        let has_argos = command_exists("argos-translate");

        let local = |line: &str| -> Option<String> {
            if use_libretranslate
                && let Ok(tr) = translate_via_libretranslate(line, &normalized_target)
            {
                return Some(tr);
            }
            if has_trans && let Ok(tr) = translate_via_trans_cli(line, &normalized_target) {
                return Some(tr);
            }
            if has_argos && let Ok(tr) = translate_via_argos_cli(line, &normalized_target) {
                return Some(tr);
            }
            None
        };
        let remote = |text: &str| translate_via_public_https(text, &normalized_target);
        translate_builtin_core(lines, public, &local, &remote)
    }
}

/// Built-in translation: local engines first, then (only if allowed) the public service, batched.
/// The engines are injected so the policy and batching are testable without a network.
fn translate_builtin_core(
    lines: &[String],
    public: PublicFallback,
    local: &dyn Fn(&str) -> Option<String>,
    remote: &dyn Fn(&str) -> MediaResult<String>,
) -> MediaResult<Vec<String>> {
    let mut results: Vec<Option<String>> = vec![None; lines.len()];
    let mut pending: Vec<usize> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            results[i] = Some(line.clone());
        } else if let Some(tr) = local(line) {
            results[i] = Some(tr);
        } else {
            pending.push(i);
        }
    }
    if !pending.is_empty() {
        if public == PublicFallback::Denied {
            return Err(MediaError::PublicTranslationNotAllowed);
        }
        let texts: Vec<String> = pending.iter().map(|&i| lines[i].clone()).collect();
        let translated = translate_public_batched(&texts, remote)?;
        for (index, tr) in pending.into_iter().zip(translated) {
            results[index] = Some(tr);
        }
    }
    Ok(results.into_iter().map(Option::unwrap_or_default).collect())
}

/// Groups consecutive lines so each request stays under `max_chars` (joined with newlines).
/// A line longer than `max_chars` is its own group.
fn plan_public_chunks(lines: &[String], max_chars: usize) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_len = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let len = line.chars().count();
        let added = if current.is_empty() { len } else { len + 1 };
        if !current.is_empty() && current_len + added > max_chars {
            groups.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current_len += if current.is_empty() { len } else { len + 1 };
        current.push(i);
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

/// Splits an over-long line at whitespace into pieces of at most `max_chars` characters.
fn split_long_line(line: &str, max_chars: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    for word in line.split_whitespace() {
        let word_len = word.chars().count();
        if !current.is_empty() && current.chars().count() + 1 + word_len > max_chars {
            pieces.push(std::mem::take(&mut current));
        }
        // A single word longer than the limit is cut hard.
        let mut rest = word;
        while rest.chars().count() > max_chars {
            let cut = rest
                .char_indices()
                .nth(max_chars)
                .map_or(rest.len(), |(i, _)| i);
            if !current.is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            pieces.push(rest[..cut].to_string());
            rest = &rest[cut..];
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(rest);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

/// Translates through the public service with as few requests as possible. Lines are batched; if the
/// service does not return one line per input line, that batch is redone line by line.
fn translate_public_batched(
    texts: &[String],
    remote: &dyn Fn(&str) -> MediaResult<String>,
) -> MediaResult<Vec<String>> {
    let single = |line: &str| -> MediaResult<String> {
        if line.chars().count() <= PUBLIC_MAX_CHARS {
            return remote(line);
        }
        let parts = split_long_line(line, PUBLIC_MAX_CHARS)
            .iter()
            .map(|p| remote(p))
            .collect::<MediaResult<Vec<_>>>()?;
        Ok(parts.join(" "))
    };
    let mut out = vec![String::new(); texts.len()];
    for group in plan_public_chunks(texts, PUBLIC_MAX_CHARS) {
        if group.len() > 1 {
            let joined = group
                .iter()
                .map(|&i| texts[i].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let translated = remote(&joined)?;
            let parts: Vec<&str> = translated.split('\n').collect();
            if parts.len() == group.len() {
                for (&i, part) in group.iter().zip(parts) {
                    out[i] = part.trim().to_string();
                }
                continue;
            }
        }
        for &i in &group {
            out[i] = single(&texts[i])?;
        }
    }
    Ok(out)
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
    let agent = snapshotty_core::http::agent_builder()
        .timeout_connect(Duration::from_millis(250))
        .timeout_read(Duration::from_millis(400))
        .build();
    agent.get("http://127.0.0.1:5000/languages").call().is_ok()
}

fn translate_via_libretranslate(text: &str, target: &str) -> MediaResult<String> {
    let agent = snapshotty_core::http::agent_builder()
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

/// Request URL for the public service. The source language is auto-detected: guessing it (as an
/// earlier version did) returned non-Latin text unchanged.
fn public_translation_url(text: &str, target: &str) -> String {
    format!(
        "https://{PUBLIC_SERVICE_HOST}/get?q={}&langpair=Autodetect%7C{}",
        percent_encode_component(text),
        percent_encode_component(target)
    )
}

/// Extracts the translation from a public-service reply. The service reports its own errors (such as
/// "query length limit exceeded") inside an HTTP 200 reply, via `responseStatus`.
fn parse_public_translation(val: &serde_json::Value) -> MediaResult<String> {
    let status = val.get("responseStatus").and_then(|s| {
        s.as_u64()
            .or_else(|| s.as_str().and_then(|t| t.parse::<u64>().ok()))
    });
    if let Some(code) = status
        && code != 200
    {
        let details = val
            .get("responseDetails")
            .and_then(|d| d.as_str())
            .unwrap_or("request rejected");
        return Err(MediaError::TranslationFailed(format!(
            "{PUBLIC_SERVICE_HOST} answered {code}: {details}"
        )));
    }
    val.get("responseData")
        .and_then(|d| d.get("translatedText"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| MediaError::InvalidResponse("missing translatedText".to_string()))
}

fn translate_via_public_https(text: &str, target: &str) -> MediaResult<String> {
    let agent = snapshotty_core::http::agent_builder()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .build();
    match agent.get(&public_translation_url(text, target)).call() {
        Ok(resp) => {
            let val: serde_json::Value = resp
                .into_json()
                .map_err(|e| MediaError::InvalidResponse(e.to_string()))?;
            parse_public_translation(&val)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn public_service_is_never_used_without_permission() {
        let calls = RefCell::new(0);
        let remote = |_: &str| -> MediaResult<String> {
            *calls.borrow_mut() += 1;
            Ok("x".into())
        };
        let no_local = |_: &str| None;
        let err = translate_builtin_core(
            &lines(&["Hallo Welt"]),
            PublicFallback::Denied,
            &no_local,
            &remote,
        )
        .unwrap_err();
        assert!(matches!(err, MediaError::PublicTranslationNotAllowed));
        assert_eq!(
            *calls.borrow(),
            0,
            "no text may leave the machine when denied"
        );

        // Denied is the default everywhere.
        assert_eq!(PublicFallback::default(), PublicFallback::Denied);

        // A local engine needs no permission, and blank lines never reach any engine.
        let local = |l: &str| Some(format!("local:{l}"));
        let out = translate_builtin_core(
            &lines(&["a", "  ", "b"]),
            PublicFallback::Denied,
            &local,
            &remote,
        )
        .unwrap();
        assert_eq!(out, ["local:a", "  ", "local:b"]);
        assert_eq!(*calls.borrow(), 0);
    }

    #[test]
    fn only_lines_a_local_engine_could_not_do_go_to_the_public_service() {
        let sent = RefCell::new(Vec::<String>::new());
        let remote = |t: &str| -> MediaResult<String> {
            sent.borrow_mut().push(t.to_string());
            Ok(t.to_uppercase())
        };
        let local = |l: &str| (l == "known").then(|| "KNOWN-LOCAL".to_string());
        let out = translate_builtin_core(
            &lines(&["known", "foo", "bar"]),
            PublicFallback::Allowed,
            &local,
            &remote,
        )
        .unwrap();
        assert_eq!(out, ["KNOWN-LOCAL", "FOO", "BAR"]);
        assert_eq!(
            *sent.borrow(),
            ["foo\nbar"],
            "one batched request, no local line sent"
        );
    }

    #[test]
    fn requests_are_batched_under_the_length_limit() {
        let texts: Vec<String> = (0..10).map(|i| format!("{i}{}", "x".repeat(99))).collect();
        let groups = plan_public_chunks(&texts, 450);
        assert!(groups.len() < texts.len(), "lines are batched");
        for group in &groups {
            let joined: usize = group
                .iter()
                .map(|&i| texts[i].chars().count())
                .sum::<usize>()
                + group.len()
                - 1;
            assert!(joined <= 450, "{group:?} is {joined} chars");
        }
        let flat: Vec<usize> = groups.concat();
        assert_eq!(
            flat,
            (0..10).collect::<Vec<_>>(),
            "order is preserved, nothing lost"
        );
        assert_eq!(plan_public_chunks(&[], 450), Vec::<Vec<usize>>::new());
    }

    #[test]
    fn a_mismatched_batch_reply_is_redone_line_by_line() {
        let calls = RefCell::new(Vec::<String>::new());
        // The service merges the lines into one.
        let remote = |t: &str| -> MediaResult<String> {
            calls.borrow_mut().push(t.to_string());
            Ok(t.replace('\n', " ").to_uppercase())
        };
        let out = translate_public_batched(&lines(&["one", "two"]), &remote).unwrap();
        assert_eq!(out, ["ONE", "TWO"]);
        assert_eq!(*calls.borrow(), ["one\ntwo", "one", "two"]);
    }

    #[test]
    fn long_lines_are_split_at_whitespace_and_never_exceed_the_limit() {
        let long = "word ".repeat(300);
        let pieces = split_long_line(&long, 450);
        assert!(pieces.len() >= 4);
        assert!(pieces.iter().all(|p| p.chars().count() <= 450));
        assert_eq!(
            pieces.join(" ").split_whitespace().count(),
            300,
            "no word lost"
        );
        // One unbroken string is cut hard, on character boundaries.
        let cjk = "日".repeat(1000);
        let cut = split_long_line(&cjk, 450);
        assert_eq!(cut.iter().map(|p| p.chars().count()).sum::<usize>(), 1000);
        assert!(cut.iter().all(|p| p.chars().count() <= 450));

        let remote = |t: &str| -> MediaResult<String> {
            assert!(t.chars().count() <= PUBLIC_MAX_CHARS);
            Ok(t.to_uppercase())
        };
        let out = translate_public_batched(&[long.trim().to_string()], &remote).unwrap();
        assert_eq!(out[0].split_whitespace().count(), 300);
    }

    #[test]
    fn public_request_autodetects_the_source_language() {
        let url = public_translation_url("今日は雨", "en");
        assert!(url.starts_with("https://api.mymemory.translated.net/get?q="));
        assert!(url.ends_with("&langpair=Autodetect%7Cen"), "{url}");
        assert!(!url.contains("es%7C") && !url.contains("en%7Cen"));
        assert!(!url.contains("lingva"));
        assert!(url.contains("%E4%BB%8A"), "text is percent-encoded");
    }

    #[test]
    fn public_replies_are_parsed_and_service_errors_surface() {
        let ok = serde_json::json!({"responseStatus": 200,
            "responseData": {"translatedText": " It's raining today. "}});
        assert_eq!(
            parse_public_translation(&ok).unwrap(),
            "It's raining today."
        );
        // The service reports failures inside an HTTP 200 reply, as a number or a string.
        for status in [serde_json::json!(403), serde_json::json!("403")] {
            let rejected = serde_json::json!({"responseStatus": status,
                "responseDetails": "QUERY LENGTH LIMIT EXCEEDED",
                "responseData": {"translatedText": "QUERY LENGTH LIMIT EXCEEDED"}});
            let err = parse_public_translation(&rejected).unwrap_err().to_string();
            assert!(err.contains("403") && err.contains("LIMIT"), "{err}");
        }
        assert!(parse_public_translation(&serde_json::json!({})).is_err());
    }
}
