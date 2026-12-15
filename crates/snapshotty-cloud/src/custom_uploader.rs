use crate::types::{
    CloudError, CloudExpireTime, CloudProvider, CloudProviderType, CloudUploadResult, HttpResponse,
    build_ureq_agent, execute_ureq_reader, http_status_reason, mime_type_for_path, parse_http_url,
    percent_encode_unreserved,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_TIMEOUT_SECS: f64 = 60.0;
pub const DEFAULT_FILE_FIELD: &str = "file";
const MULTIPART_CHUNK_SIZE: usize = 1024 * 1024;
const TEST_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CustomUploaderError {
    #[error("Custom uploader not found")]
    UploaderNotFound,
    #[error("Invalid request URL")]
    InvalidRequestUrl,
    #[error("Unresolved secret: {0}")]
    UnresolvedSecret(String),
    #[error("Unsupported token: {0}")]
    UnsupportedToken(String),
    #[error("Invalid regular expression: {0}")]
    InvalidRegex(String),
    #[error("Invalid JSONPath: {0}")]
    InvalidJsonPath(String),
    #[error("Could not find {field} in response")]
    ValueNotFound { field: String },
    #[error("Invalid URL in {field}")]
    InvalidResultUrl { field: String },
    #[error("Custom uploader limit reached ({0})")]
    LimitReached(usize),
    #[error("Invalid import file")]
    InvalidImportFile,
    #[error("Custom uploaders cannot be exported in credential archives")]
    TransferUnsupported,
}

impl From<CustomUploaderError> for CloudError {
    fn from(err: CustomUploaderError) -> Self {
        CloudError::CustomUploader(err.to_string())
    }
}

/// Trait for resolving and storing `{secret:NAME}` values at upload time.
pub trait SecretLookup: Send + Sync {
    fn secret_value(&self, name: &str) -> Option<String>;

    fn store_secret(&mut self, _name: &str, _value: &str) -> Result<(), CustomUploaderError> {
        Err(CustomUploaderError::UnresolvedSecret(
            "Secret store is read-only".to_string(),
        ))
    }
}

#[derive(Debug, Default, Clone)]
pub struct HashMapSecretLookup {
    pub secrets: HashMap<String, String>,
}

impl HashMapSecretLookup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.secrets.insert(name.into(), value.into());
    }
}

impl SecretLookup for HashMapSecretLookup {
    fn secret_value(&self, name: &str) -> Option<String> {
        self.secrets.get(name).cloned()
    }

    fn store_secret(&mut self, name: &str, value: &str) -> Result<(), CustomUploaderError> {
        self.secrets.insert(name.to_string(), value.to_string());
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CustomHttpMethod {
    #[default]
    #[serde(rename = "POST", alias = "post")]
    Post,
    #[serde(rename = "PUT", alias = "put")]
    Put,
    #[serde(rename = "PATCH", alias = "patch")]
    Patch,
}

impl CustomHttpMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
        }
    }

    pub fn from_str_tolerant(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct KeyValue {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
}

impl KeyValue {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomUploaderBody {
    Multipart {
        file_field: String,
        extra_fields: Vec<KeyValue>,
    },
    Binary,
    FormUrlEncoded {
        fields: Vec<KeyValue>,
    },
}

impl Default for CustomUploaderBody {
    fn default() -> Self {
        Self::Multipart {
            file_field: DEFAULT_FILE_FIELD.to_string(),
            extra_fields: Vec::new(),
        }
    }
}

impl Serialize for CustomUploaderBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Repr<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            file_field: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fields: Option<&'a [KeyValue]>,
        }
        let repr = match self {
            Self::Multipart {
                file_field,
                extra_fields,
            } => Repr {
                kind: "multipart",
                file_field: Some(file_field),
                fields: Some(extra_fields),
            },
            Self::Binary => Repr {
                kind: "binary",
                file_field: None,
                fields: None,
            },
            Self::FormUrlEncoded { fields } => Repr {
                kind: "formURLEncoded",
                file_field: None,
                fields: Some(fields),
            },
        };
        repr.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CustomUploaderBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Repr {
            #[serde(rename = "type", default)]
            kind: Option<String>,
            #[serde(default, alias = "file_field")]
            file_field: Option<String>,
            #[serde(default)]
            fields: Vec<KeyValue>,
        }
        let repr = Repr::deserialize(deserializer)?;
        match repr.kind.as_deref() {
            Some("binary") => Ok(Self::Binary),
            Some("formURLEncoded") | Some("form_url_encoded") => Ok(Self::FormUrlEncoded {
                fields: repr.fields,
            }),
            _ => {
                let trimmed = repr
                    .file_field
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_FILE_FIELD)
                    .to_string();
                Ok(Self::Multipart {
                    file_field: trimmed,
                    extra_fields: repr.fields,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ResponseExtractor {
    #[default]
    PlainText,
    JsonPath(String),
    Regex(String),
    Template(String),
}

impl ResponseExtractor {
    pub fn expression(&self) -> &str {
        match self {
            Self::PlainText => "",
            Self::JsonPath(v) | Self::Regex(v) | Self::Template(v) => v.as_str(),
        }
    }
}

impl Serialize for ResponseExtractor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Repr<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            value: Option<&'a str>,
        }
        let repr = match self {
            Self::PlainText => Repr {
                kind: "plainText",
                value: None,
            },
            Self::JsonPath(v) => Repr {
                kind: "jsonPath",
                value: Some(v),
            },
            Self::Regex(v) => Repr {
                kind: "regex",
                value: Some(v),
            },
            Self::Template(v) => Repr {
                kind: "template",
                value: Some(v),
            },
        };
        repr.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ResponseExtractor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        struct Repr {
            #[serde(rename = "type", default)]
            kind: Option<String>,
            #[serde(default)]
            value: String,
        }
        let repr = Repr::deserialize(deserializer)?;
        Ok(match repr.kind.as_deref() {
            Some("jsonPath") | Some("json_path") => Self::JsonPath(repr.value),
            Some("regex") => Self::Regex(repr.value),
            Some("template") => Self::Template(repr.value),
            _ => Self::PlainText,
        })
    }
}

/// User-defined HTTP upload destination (ShareX-compatible custom uploader).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomUploaderDefinition {
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub method: CustomHttpMethod,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: Vec<KeyValue>,
    #[serde(default)]
    pub query: Vec<KeyValue>,
    #[serde(default)]
    pub body: CustomUploaderBody,
    #[serde(default, alias = "response_url")]
    pub response_url: ResponseExtractor,
    #[serde(default, alias = "thumbnail_url")]
    pub thumbnail_url: Option<ResponseExtractor>,
    #[serde(default, alias = "deletion_url")]
    pub deletion_url: Option<ResponseExtractor>,
    #[serde(default, alias = "error_message")]
    pub error_message: Option<ResponseExtractor>,
    #[serde(default = "default_timeout_secs")]
    pub timeout: f64,
}

fn default_timeout_secs() -> f64 {
    DEFAULT_TIMEOUT_SECS
}

impl Default for CustomUploaderDefinition {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            method: CustomHttpMethod::Post,
            url: String::new(),
            headers: Vec::new(),
            query: Vec::new(),
            body: CustomUploaderBody::default(),
            response_url: ResponseExtractor::PlainText,
            thumbnail_url: None,
            deletion_url: None,
            error_message: None,
            timeout: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl CustomUploaderDefinition {
    pub fn duplicated(&self, new_name: impl Into<String>) -> Self {
        let mut copy = self.clone();
        copy.id = Uuid::new_v4();
        copy.name = new_name.into();
        copy
    }
}

// ---------------------------------------------------------------------------
// Template parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSegment {
    Literal(String),
    Token {
        name: String,
        argument: Option<String>,
    },
}

pub struct CustomUploaderTemplate;

impl CustomUploaderTemplate {
    pub fn parse(template: &str) -> Vec<TemplateSegment> {
        let chars: Vec<char> = template.chars().collect();
        let mut segments = Vec::new();
        let mut literal = String::new();
        let mut idx = 0;

        while idx < chars.len() {
            let ch = chars[idx];
            if ch == '\\' && idx + 1 < chars.len() && matches!(chars[idx + 1], '{' | '}' | '\\') {
                literal.push(chars[idx + 1]);
                idx += 2;
                continue;
            }
            if ch == '{'
                && let Some((seg, end_idx)) = Self::parse_token(&chars, idx)
            {
                if !literal.is_empty() {
                    segments.push(TemplateSegment::Literal(std::mem::take(&mut literal)));
                }
                segments.push(seg);
                idx = end_idx + 1;
                continue;
            }
            literal.push(ch);
            idx += 1;
        }
        if !literal.is_empty() {
            segments.push(TemplateSegment::Literal(literal));
        }
        segments
    }

    pub fn render<F>(template: &str, mut resolve: F) -> Result<String, CustomUploaderError>
    where
        F: FnMut(&str, Option<&str>) -> Result<String, CustomUploaderError>,
    {
        let mut output = String::new();
        for seg in Self::parse(template) {
            match seg {
                TemplateSegment::Literal(text) => output.push_str(&text),
                TemplateSegment::Token { name, argument } => {
                    output.push_str(&resolve(&name, argument.as_deref())?);
                }
            }
        }
        Ok(output)
    }

    pub fn tokens(template: &str) -> Vec<(String, Option<String>)> {
        Self::parse(template)
            .into_iter()
            .filter_map(|seg| match seg {
                TemplateSegment::Token { name, argument } => Some((name, argument)),
                TemplateSegment::Literal(_) => None,
            })
            .collect()
    }

    fn parse_token(chars: &[char], start: usize) -> Option<(TemplateSegment, usize)> {
        let mut idx = start + 1;
        let mut name = String::new();
        while idx < chars.len() && Self::is_name_char(chars[idx], name.is_empty()) {
            name.push(chars[idx]);
            idx += 1;
        }
        if name.is_empty() || idx >= chars.len() {
            return None;
        }

        if chars[idx] == '}' {
            return Some((
                TemplateSegment::Token {
                    name: name.to_ascii_lowercase(),
                    argument: None,
                },
                idx,
            ));
        }
        if chars[idx] != ':' {
            return None;
        }

        idx += 1;
        let mut argument = String::new();
        let mut depth = 0usize;
        while idx < chars.len() {
            let ch = chars[idx];
            if ch == '\\' && idx + 1 < chars.len() {
                argument.push(ch);
                argument.push(chars[idx + 1]);
                idx += 2;
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                if depth == 0 {
                    return Some((
                        TemplateSegment::Token {
                            name: name.to_ascii_lowercase(),
                            argument: Some(argument),
                        },
                        idx,
                    ));
                }
                depth -= 1;
            }
            argument.push(ch);
            idx += 1;
        }
        None
    }

    fn is_name_char(ch: char, is_first: bool) -> bool {
        if !ch.is_ascii() {
            return false;
        }
        if ch.is_ascii_alphabetic() {
            return true;
        }
        if is_first {
            return false;
        }
        ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
    }
}

// ---------------------------------------------------------------------------
// JSONPath subset
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathComponent {
    Key(String),
    Index(usize),
}

pub struct CustomUploaderJsonPath;

impl CustomUploaderJsonPath {
    /// Parses `data.url`, `$.data.url`, `[0].url`, `files[0].url`, `data["odd key"]`.
    pub fn parse(path: &str) -> Option<Vec<JsonPathComponent>> {
        let mut chars: Vec<char> = path.trim().chars().collect();
        if chars.first() == Some(&'$') {
            chars.remove(0);
            if chars.first() == Some(&'.') {
                chars.remove(0);
            }
        }
        if chars.is_empty() {
            return Some(Vec::new());
        }

        let mut components = Vec::new();
        let mut idx = 0;
        let mut key = String::new();
        let mut expects_key = true;

        let flush_key = |key: &mut String,
                         expects_key: &mut bool,
                         components: &mut Vec<JsonPathComponent>|
         -> bool {
            if key.is_empty() {
                return !*expects_key;
            }
            components.push(JsonPathComponent::Key(std::mem::take(key)));
            *expects_key = false;
            true
        };

        while idx < chars.len() {
            match chars[idx] {
                '.' => {
                    if !flush_key(&mut key, &mut expects_key, &mut components) {
                        return None;
                    }
                    expects_key = true;
                    idx += 1;
                    if idx >= chars.len() {
                        return None;
                    }
                }
                '[' => {
                    if !key.is_empty() {
                        let _ = flush_key(&mut key, &mut expects_key, &mut components);
                    }
                    let close_rel = chars[idx..].iter().position(|&c| c == ']')?;
                    let close = idx + close_rel;
                    let inner: String = chars[idx + 1..close].iter().collect();
                    let trimmed = inner.trim();
                    if let Ok(num) = trimmed.parse::<usize>() {
                        components.push(JsonPathComponent::Index(num));
                    } else if trimmed.len() >= 2
                        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
                            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
                    {
                        let unquoted = &trimmed[1..trimmed.len() - 1];
                        components.push(JsonPathComponent::Key(unquoted.to_string()));
                    } else {
                        return None;
                    }
                    expects_key = false;
                    idx = close + 1;
                }
                ']' => return None,
                ch => {
                    key.push(ch);
                    idx += 1;
                }
            }
        }

        if !key.is_empty() {
            components.push(JsonPathComponent::Key(key));
        }

        Some(components)
    }

    pub fn evaluate<'a>(path: &str, json: &'a serde_json::Value) -> Option<&'a serde_json::Value> {
        let components = Self::parse(path)?;
        let mut current = json;
        for comp in components {
            match comp {
                JsonPathComponent::Key(k) => {
                    current = current.as_object()?.get(&k)?;
                }
                JsonPathComponent::Index(i) => {
                    current = current.as_array()?.get(i)?;
                }
            }
        }
        if current.is_null() {
            None
        } else {
            Some(current)
        }
    }

    pub fn string_at(path: &str, json_bytes: &[u8]) -> Option<String> {
        let json: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
        let val = Self::evaluate(path, &json)?;
        Some(Self::stringify(val))
    }

    pub fn stringify(val: &serde_json::Value) -> String {
        match val {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Null => "null".to_string(),
            other => serde_json::to_string(other).unwrap_or_default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Regex & URL Validator
// ---------------------------------------------------------------------------

pub struct CustomUploaderRegex;

impl CustomUploaderRegex {
    pub fn split_argument(argument: &str) -> (&str, Option<usize>) {
        let Some(bar) = argument.rfind('|') else {
            return (argument, None);
        };
        let suffix = &argument[bar + 1..];
        if !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(group) = suffix.parse::<usize>()
        {
            return (&argument[..bar], Some(group));
        }
        (argument, None)
    }

    pub fn first_match(
        pattern: &str,
        text: &str,
        group: Option<usize>,
    ) -> Result<Option<String>, CustomUploaderError> {
        let re = Regex::new(pattern)
            .map_err(|_| CustomUploaderError::InvalidRegex(pattern.to_string()))?;
        let Some(caps) = re.captures(text) else {
            return Ok(None);
        };

        let group_idx = match group {
            Some(g) => {
                if g >= caps.len() {
                    return Ok(None);
                }
                g
            }
            None => {
                if re.captures_len() > 1 {
                    1
                } else {
                    0
                }
            }
        };

        Ok(caps.get(group_idx).map(|m| m.as_str().to_string()))
    }
}

pub struct CustomUploaderUrlValidator;

impl CustomUploaderUrlValidator {
    /// Only absolute `http://` or `https://` URLs with non-empty host are accepted.
    pub fn validated_web_url(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        let parsed = parse_http_url(trimmed)?;
        if parsed.host.is_empty() {
            return None;
        }
        Some(trimmed.to_string())
    }
}

// ---------------------------------------------------------------------------
// Response & Extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomUploaderResponse {
    pub status_code: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub response_url: Option<String>,
}

impl CustomUploaderResponse {
    pub fn new(
        status_code: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
        response_url: Option<String>,
    ) -> Self {
        let lowered = headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        Self {
            status_code,
            headers: lowered,
            body,
            response_url,
        }
    }

    pub(crate) fn from_http(resp: HttpResponse) -> Self {
        let headers = resp
            .headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        Self {
            status_code: resp.status,
            headers,
            body: resp.body,
            response_url: if resp.url.is_empty() {
                None
            } else {
                Some(resp.url)
            },
        }
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status_code)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn text_prefix(&self, limit: usize) -> String {
        let full = self.text();
        if full.chars().count() > limit {
            let prefix: String = full.chars().take(limit).collect();
            format!("{prefix}…")
        } else {
            full
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomUploaderExtraction {
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub deletion_url: Option<String>,
}

pub struct CustomUploaderResponseParser;

impl CustomUploaderResponseParser {
    pub fn extract(
        extractor: &ResponseExtractor,
        response: &CustomUploaderResponse,
        file_name: &str,
        field: &str,
    ) -> Result<String, CustomUploaderError> {
        let value = match extractor {
            ResponseExtractor::PlainText => Some(response.text()),
            ResponseExtractor::JsonPath(path) => {
                if CustomUploaderJsonPath::parse(path).is_none() {
                    return Err(CustomUploaderError::InvalidJsonPath(path.clone()));
                }
                CustomUploaderJsonPath::string_at(path, &response.body)
            }
            ResponseExtractor::Regex(arg) => {
                let (pattern, group) = CustomUploaderRegex::split_argument(arg);
                CustomUploaderRegex::first_match(pattern, &response.text(), group)?
            }
            ResponseExtractor::Template(tpl) => {
                Some(Self::render_template(tpl, response, file_name, field)?)
            }
        };

        let trimmed = value.unwrap_or_default().trim().to_string();
        if trimmed.is_empty() {
            return Err(CustomUploaderError::ValueNotFound {
                field: field.to_string(),
            });
        }
        Ok(trimmed)
    }

    pub fn render_template(
        template: &str,
        response: &CustomUploaderResponse,
        file_name: &str,
        field: &str,
    ) -> Result<String, CustomUploaderError> {
        let response_text = response.text();
        CustomUploaderTemplate::render(template, |name, argument| match (name, argument) {
            ("json", Some(path)) => {
                if CustomUploaderJsonPath::parse(path).is_none() {
                    return Err(CustomUploaderError::InvalidJsonPath(path.to_string()));
                }
                CustomUploaderJsonPath::string_at(path, &response.body).ok_or_else(|| {
                    CustomUploaderError::ValueNotFound {
                        field: field.to_string(),
                    }
                })
            }
            ("regex", Some(arg)) => {
                let (pattern, group) = CustomUploaderRegex::split_argument(arg);
                CustomUploaderRegex::first_match(pattern, &response_text, group)?.ok_or_else(|| {
                    CustomUploaderError::ValueNotFound {
                        field: field.to_string(),
                    }
                })
            }
            ("response", None) => Ok(response_text.trim().to_string()),
            ("responseurl", None) => Ok(response.response_url.clone().unwrap_or_default()),
            ("header", Some(header_name)) => Ok(response
                .headers
                .get(&header_name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default()),
            ("filename", None) | ("file.name", None) => Ok(file_name.to_string()),
            _ => Err(CustomUploaderError::UnsupportedToken(
                Self::token_description(name, argument),
            )),
        })
    }

    pub fn extraction(
        response: &CustomUploaderResponse,
        uploader: &CustomUploaderDefinition,
        file_name: &str,
    ) -> Result<CustomUploaderExtraction, CustomUploaderError> {
        let raw_url = Self::extract(&uploader.response_url, response, file_name, "URL")?;
        let url = CustomUploaderUrlValidator::validated_web_url(&raw_url).ok_or_else(|| {
            CustomUploaderError::InvalidResultUrl {
                field: "URL".to_string(),
            }
        })?;

        let thumbnail_url = uploader
            .thumbnail_url
            .as_ref()
            .and_then(|ex| Self::extract(ex, response, file_name, "ThumbnailURL").ok())
            .and_then(|raw| CustomUploaderUrlValidator::validated_web_url(&raw));

        let deletion_url = uploader
            .deletion_url
            .as_ref()
            .and_then(|ex| Self::extract(ex, response, file_name, "DeletionURL").ok())
            .and_then(|raw| CustomUploaderUrlValidator::validated_web_url(&raw));

        Ok(CustomUploaderExtraction {
            url,
            thumbnail_url,
            deletion_url,
        })
    }

    pub fn error_message(
        response: &CustomUploaderResponse,
        uploader: &CustomUploaderDefinition,
    ) -> String {
        if let Some(ref ex) = uploader.error_message
            && let Ok(msg) = Self::extract(ex, response, "", "ErrorMessage")
        {
            return msg.chars().take(200).collect();
        }
        let body_text = response.text();
        let trimmed = body_text.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(200).collect();
        }
        http_status_reason(response.status_code).to_string()
    }

    pub fn token_description(name: &str, argument: Option<&str>) -> String {
        match argument {
            Some(arg) => format!("{{{name}:{arg}}}"),
            None => format!("{{{name}}}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Request Builder & Streaming Multipart Body
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedBody {
    Multipart {
        file_field: String,
        fields: Vec<KeyValue>,
    },
    Binary,
    FormUrlEncoded {
        fields: Vec<KeyValue>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<KeyValue>,
    pub body: ResolvedBody,
    pub timeout_secs: f64,
}

pub struct CustomUploaderRequestBuilder;

impl CustomUploaderRequestBuilder {
    pub fn resolve(
        uploader: &CustomUploaderDefinition,
        file_name: &str,
        secrets: Option<&dyn SecretLookup>,
    ) -> Result<ResolvedRequest, CustomUploaderError> {
        let url_template = uploader.url.trim();
        let url_segments = CustomUploaderTemplate::parse(url_template);
        let is_single_token = matches!(url_segments.as_slice(), [TemplateSegment::Token { .. }]);

        let rendered_url =
            Self::render_request_template(url_template, file_name, secrets, !is_single_token)?;
        let parsed = parse_http_url(&rendered_url).ok_or(CustomUploaderError::InvalidRequestUrl)?;
        if parsed.host.is_empty() {
            return Err(CustomUploaderError::InvalidRequestUrl);
        }

        let query_pairs = Self::render_pairs(&uploader.query, file_name, secrets)?;
        let final_url = if query_pairs.is_empty() {
            rendered_url
        } else {
            let encoded_query = query_pairs
                .iter()
                .map(|kv| {
                    format!(
                        "{}={}",
                        Self::percent_encode_component(&kv.key),
                        Self::percent_encode_component(&kv.value)
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            if rendered_url.contains('?') {
                format!("{rendered_url}&{encoded_query}")
            } else {
                format!("{rendered_url}?{encoded_query}")
            }
        };

        let body = match &uploader.body {
            CustomUploaderBody::Multipart {
                file_field,
                extra_fields,
            } => {
                let resolved_field =
                    Self::render_request_template(file_field, file_name, secrets, false)?;
                let trimmed = resolved_field.trim();
                ResolvedBody::Multipart {
                    file_field: if trimmed.is_empty() {
                        DEFAULT_FILE_FIELD.to_string()
                    } else {
                        trimmed.to_string()
                    },
                    fields: Self::render_pairs(extra_fields, file_name, secrets)?,
                }
            }
            CustomUploaderBody::Binary => ResolvedBody::Binary,
            CustomUploaderBody::FormUrlEncoded { fields } => ResolvedBody::FormUrlEncoded {
                fields: Self::render_pairs(fields, file_name, secrets)?,
            },
        };

        let headers = Self::render_pairs(&uploader.headers, file_name, secrets)?;
        let timeout_secs = if uploader.timeout > 0.0 {
            uploader.timeout
        } else {
            DEFAULT_TIMEOUT_SECS
        };

        Ok(ResolvedRequest {
            url: final_url,
            method: uploader.method.as_str().to_string(),
            headers,
            body,
            timeout_secs,
        })
    }

    fn render_pairs(
        pairs: &[KeyValue],
        file_name: &str,
        secrets: Option<&dyn SecretLookup>,
    ) -> Result<Vec<KeyValue>, CustomUploaderError> {
        let mut out = Vec::new();
        for pair in pairs {
            if pair.key.trim().is_empty() {
                continue;
            }
            let k = Self::render_request_template(&pair.key, file_name, secrets, false)?;
            let v = Self::render_request_template(&pair.value, file_name, secrets, false)?;
            out.push(KeyValue::new(k, v));
        }
        Ok(out)
    }

    pub fn render_request_template(
        template: &str,
        file_name: &str,
        secrets: Option<&dyn SecretLookup>,
        encode_for_url: bool,
    ) -> Result<String, CustomUploaderError> {
        CustomUploaderTemplate::render(template, |name, argument| {
            let value = match (name, argument) {
                ("filename", None) | ("file.name", None) => file_name.to_string(),
                ("secret", Some(secret_name)) => {
                    let trimmed = secret_name.trim();
                    secrets
                        .and_then(|s| s.secret_value(trimmed))
                        .ok_or_else(|| CustomUploaderError::UnresolvedSecret(trimmed.to_string()))?
                }
                _ => {
                    return Err(CustomUploaderError::UnsupportedToken(
                        CustomUploaderResponseParser::token_description(name, argument),
                    ));
                }
            };
            if encode_for_url {
                Ok(Self::percent_encode_component(&value))
            } else {
                Ok(value)
            }
        })
    }

    pub fn percent_encode_component(value: &str) -> String {
        percent_encode_unreserved(value)
    }

    pub fn form_url_encoded(fields: &[KeyValue]) -> Vec<u8> {
        fields
            .iter()
            .map(|kv| {
                format!(
                    "{}={}",
                    Self::percent_encode_component(&kv.key),
                    Self::percent_encode_component(&kv.value)
                )
            })
            .collect::<Vec<_>>()
            .join("&")
            .into_bytes()
    }

    /// RFC 7230 token characters only.
    pub fn is_valid_header_name(name: &str) -> bool {
        !name.is_empty()
            && name.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
    }
}

pub struct CustomUploaderMultipartBody;

impl CustomUploaderMultipartBody {
    pub fn make_boundary() -> String {
        format!("SnapshottyBoundary-{}", Uuid::new_v4())
    }

    pub fn sanitize_header_value(value: &str) -> String {
        value.replace('"', "%22").replace(['\r', '\n'], "")
    }

    /// Streams fields, file header, file contents (1 MB chunks), and closing boundary to `destination`.
    pub fn write_to_file(
        fields: &[KeyValue],
        file_field: &str,
        file_path: &Path,
        file_name: &str,
        content_type: &str,
        boundary: &str,
        destination: &Path,
    ) -> Result<u64, CloudError> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output = File::create(destination)?;
        let mut input = File::open(file_path)?;
        let mut written: u64 = 0;

        for field in fields {
            let part = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                Self::sanitize_header_value(&field.key),
                field.value
            );
            output.write_all(part.as_bytes())?;
            written += part.len() as u64;
        }

        let file_header = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            Self::sanitize_header_value(file_field),
            Self::sanitize_header_value(file_name),
            Self::sanitize_header_value(content_type)
        );
        output.write_all(file_header.as_bytes())?;
        written += file_header.len() as u64;

        let mut buf = vec![0u8; MULTIPART_CHUNK_SIZE];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            written += n as u64;
        }

        let closing = format!("\r\n--{boundary}--\r\n");
        output.write_all(closing.as_bytes())?;
        written += closing.len() as u64;
        output.flush()?;

        Ok(written)
    }
}

// ---------------------------------------------------------------------------
// Engine & Test Runner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomUploaderTestOutcome {
    pub status_code: Option<u16>,
    pub response_body: String,
    pub extracted_url: Option<String>,
    pub error: Option<String>,
}

pub struct CustomUploaderEngine {
    temporary_dir: PathBuf,
}

impl Default for CustomUploaderEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CustomUploaderEngine {
    pub fn new() -> Self {
        Self::with_temp_dir(std::env::temp_dir().join("SnapshottyCustomUploader"))
    }

    pub fn with_temp_dir(temporary_dir: PathBuf) -> Self {
        Self { temporary_dir }
    }

    pub fn upload(
        &self,
        file_path: &Path,
        uploader: &CustomUploaderDefinition,
        secrets: Option<&dyn SecretLookup>,
        content_type: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        if !file_path.exists() {
            return Err(CloudError::FileNotFound(file_path.to_path_buf()));
        }
        let file_size = std::fs::metadata(file_path)?.len();
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload");
        let resolved_ct = content_type.unwrap_or_else(|| mime_type_for_path(file_path));

        let response = self.send(file_path, uploader, secrets, Some(resolved_ct), progress)?;
        Self::result(&response, uploader, file_name, file_size, resolved_ct)
    }

    pub fn send(
        &self,
        file_path: &Path,
        uploader: &CustomUploaderDefinition,
        secrets: Option<&dyn SecretLookup>,
        content_type: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CustomUploaderResponse, CloudError> {
        if !file_path.exists() {
            return Err(CloudError::FileNotFound(file_path.to_path_buf()));
        }
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload");
        let resolved = CustomUploaderRequestBuilder::resolve(uploader, file_name, secrets)?;
        let mime_type = content_type.unwrap_or_else(|| mime_type_for_path(file_path));

        let mut headers: Vec<(String, String)> = Vec::new();
        for h in &resolved.headers {
            let name = h.key.trim();
            if !CustomUploaderRequestBuilder::is_valid_header_name(name) {
                continue;
            }
            let value = h.value.replace(['\r', '\n'], "");
            headers.push((name.to_string(), value));
        }

        let mut temp_file: Option<PathBuf> = None;
        let upload_source: PathBuf = match &resolved.body {
            ResolvedBody::Multipart { file_field, fields } => {
                let boundary = CustomUploaderMultipartBody::make_boundary();
                headers.push((
                    "Content-Type".to_string(),
                    format!("multipart/form-data; boundary={boundary}"),
                ));
                let dest = self
                    .temporary_dir
                    .join(format!("{}.multipart", Uuid::new_v4()));
                CustomUploaderMultipartBody::write_to_file(
                    fields, file_field, file_path, file_name, mime_type, &boundary, &dest,
                )?;
                temp_file = Some(dest.clone());
                dest
            }
            ResolvedBody::Binary => {
                if !headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                {
                    headers.push(("Content-Type".to_string(), mime_type.to_string()));
                }
                file_path.to_path_buf()
            }
            ResolvedBody::FormUrlEncoded { fields } => {
                headers.push((
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                ));
                std::fs::create_dir_all(&self.temporary_dir)?;
                let dest = self.temporary_dir.join(format!("{}.form", Uuid::new_v4()));
                let encoded = CustomUploaderRequestBuilder::form_url_encoded(fields);
                std::fs::write(&dest, &encoded)?;
                temp_file = Some(dest.clone());
                dest
            }
        };

        let result = self.perform_with_redirect_policy(
            &resolved.method,
            &resolved.url,
            &headers,
            &upload_source,
            resolved.timeout_secs.ceil() as u64,
            progress,
        );

        if let Some(ref p) = temp_file {
            let _ = std::fs::remove_file(p);
        }

        result
    }

    fn perform_with_redirect_policy(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        source_path: &Path,
        timeout_secs: u64,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CustomUploaderResponse, CloudError> {
        // Redirects disabled on agent so we enforce same-host & no HTTPS->HTTP downgrade.
        let agent = build_ureq_agent(timeout_secs, 0);
        let mut current_url = url.to_string();

        for _ in 0..5 {
            let file_len = std::fs::metadata(source_path)?.len();
            let mut body_headers = headers.to_vec();
            body_headers.push(("Content-Length".to_string(), file_len.to_string()));

            if let Some(cb) = progress {
                cb(0.1);
            }

            let file = File::open(source_path)?;
            let progress_reader = ProgressReader {
                inner: file,
                total: file_len,
                read: 0,
                callback: progress,
            };

            let resp =
                execute_ureq_reader(&agent, method, &current_url, &body_headers, progress_reader)?;

            if (300..400).contains(&resp.status)
                && let Some(location) = resp.header("location")
            {
                let target = resolve_redirect_url(&current_url, location);
                if Self::allows_redirect(&current_url, &target) {
                    current_url = target;
                    continue;
                }
            }

            if let Some(cb) = progress {
                cb(1.0);
            }
            return Ok(CustomUploaderResponse::from_http(resp));
        }

        Err(CloudError::NetworkError("Too many redirects".to_string()))
    }

    /// Only same-host redirects that never downgrade `https` -> `http` are allowed.
    pub fn allows_redirect(original: &str, target: &str) -> bool {
        let (Some(orig), Some(tgt)) = (parse_http_url(original), parse_http_url(target)) else {
            return false;
        };
        if !orig.host.eq_ignore_ascii_case(&tgt.host) {
            return false;
        }
        if orig.scheme == "https" {
            tgt.scheme == "https"
        } else {
            tgt.scheme == "http" || tgt.scheme == "https"
        }
    }

    pub fn result(
        response: &CustomUploaderResponse,
        uploader: &CustomUploaderDefinition,
        file_name: &str,
        file_size: u64,
        content_type: &str,
    ) -> Result<CloudUploadResult, CloudError> {
        if !response.is_success() {
            return Err(CloudError::UploadFailed {
                status_code: response.status_code,
                message: CustomUploaderResponseParser::error_message(response, uploader),
            });
        }
        let extraction = CustomUploaderResponseParser::extraction(response, uploader, file_name)?;
        Ok(CloudUploadResult {
            key: extraction.url.clone(),
            public_url: extraction.url,
            delete_url: extraction.deletion_url,
            content_type: content_type.to_string(),
            file_size,
        })
    }

    /// Sends a generated 1×1 transparent PNG with `uploader` and summarizes the raw response.
    pub fn test_uploader(
        &self,
        uploader: &CustomUploaderDefinition,
        secrets: Option<&dyn SecretLookup>,
    ) -> CustomUploaderTestOutcome {
        let png_bytes = match BASE64_STANDARD.decode(TEST_PNG_BASE64) {
            Ok(bytes) => bytes,
            Err(err) => {
                return CustomUploaderTestOutcome {
                    status_code: None,
                    response_body: String::new(),
                    extracted_url: None,
                    error: Some(err.to_string()),
                };
            }
        };

        let dir = self.temporary_dir.join(format!("test-{}", Uuid::new_v4()));
        let file_path = dir.join("snapshotty-test.png");
        let outcome = (|| -> Result<CustomUploaderTestOutcome, CloudError> {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&file_path, &png_bytes)?;
            let resp = self.send(&file_path, uploader, secrets, Some("image/png"), None)?;
            let preview = resp.text_prefix(2048);
            if !resp.is_success() {
                return Ok(CustomUploaderTestOutcome {
                    status_code: Some(resp.status_code),
                    response_body: preview,
                    extracted_url: None,
                    error: Some(CustomUploaderResponseParser::error_message(&resp, uploader)),
                });
            }
            match CustomUploaderResponseParser::extraction(&resp, uploader, "snapshotty-test.png") {
                Ok(ex) => Ok(CustomUploaderTestOutcome {
                    status_code: Some(resp.status_code),
                    response_body: preview,
                    extracted_url: Some(ex.url),
                    error: None,
                }),
                Err(err) => Ok(CustomUploaderTestOutcome {
                    status_code: Some(resp.status_code),
                    response_body: preview,
                    extracted_url: None,
                    error: Some(err.to_string()),
                }),
            }
        })();

        let _ = std::fs::remove_dir_all(&dir);

        match outcome {
            Ok(ok) => ok,
            Err(err) => CustomUploaderTestOutcome {
                status_code: None,
                response_body: String::new(),
                extracted_url: None,
                error: Some(err.to_string()),
            },
        }
    }
}

struct ProgressReader<'a> {
    inner: File,
    total: u64,
    read: u64,
    callback: Option<&'a dyn Fn(f64)>,
}

impl Read for ProgressReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if let Some(cb) = self.callback
            && self.total > 0
        {
            cb(((self.read as f64) / (self.total as f64)).min(1.0));
        }
        Ok(n)
    }
}

fn resolve_redirect_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some(parsed) = parse_http_url(base) {
        let port_part = parsed.port.map(|p| format!(":{p}")).unwrap_or_default();
        if location.starts_with('/') {
            return format!("{}://{}{port_part}{location}", parsed.scheme, parsed.host);
        }
        return format!("{}://{}{port_part}/{location}", parsed.scheme, parsed.host);
    }
    location.to_string()
}

// ---------------------------------------------------------------------------
// ShareX .sxcu Importer & Secret Candidate Detector
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomUploaderImportWarning {
    UnsupportedToken { field: String, token: String },
    UnsupportedBody(String),
    BodyWithoutFile(String),
    UnsupportedMethod(String),
    IgnoredField(String),
    RemovedSecret { field: String, token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretCandidateLocation {
    Header,
    Query,
    BodyField,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CustomUploaderSecretCandidate {
    pub location: SecretCandidateLocation,
    pub field_name: String,
    pub suggested_secret_name: String,
}

impl CustomUploaderSecretCandidate {
    /// Returns true if a header/parameter/field name likely holds a credential.
    pub fn looks_like_credential(name: &str) -> bool {
        let lowered = name.to_ascii_lowercase();
        if lowered == "authorization" || lowered == "proxy-authorization" {
            return true;
        }
        ["key", "token", "secret", "password", "auth"]
            .iter()
            .any(|needle| lowered.contains(needle))
    }

    pub fn suggested_name(uploader_name: &str, field_name: &str) -> String {
        fn sanitize(text: &str) -> String {
            let mut result = String::new();
            let mut last_underscore = false;
            for ch in text.to_ascii_uppercase().chars() {
                if ch.is_ascii_alphanumeric() {
                    result.push(ch);
                    last_underscore = false;
                } else if !last_underscore && !result.is_empty() {
                    result.push('_');
                    last_underscore = true;
                }
            }
            result.trim_end_matches('_').to_string()
        }

        let parts: Vec<String> = [sanitize(uploader_name), sanitize(field_name)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let joined = if parts.is_empty() {
            "SECRET".to_string()
        } else {
            parts.join("_")
        };
        joined.chars().take(64).collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CustomUploaderImportResult {
    pub uploader: CustomUploaderDefinition,
    pub warnings: Vec<CustomUploaderImportWarning>,
    pub secret_candidates: Vec<CustomUploaderSecretCandidate>,
}

pub struct CustomUploaderSxcuImporter;

impl CustomUploaderSxcuImporter {
    pub const FILE_EXTENSION: &'static str = "sxcu";

    /// Parse a ShareX `.sxcu` JSON file into a [`CustomUploaderDefinition`].
    pub fn import_uploader(
        data: &[u8],
        fallback_name: &str,
    ) -> Result<CustomUploaderImportResult, CustomUploaderError> {
        let root: serde_json::Value =
            serde_json::from_slice(data).map_err(|_| CustomUploaderError::InvalidImportFile)?;
        let obj = root
            .as_object()
            .ok_or(CustomUploaderError::InvalidImportFile)?;
        let raw_text = String::from_utf8_lossy(data);

        // Case-insensitive lookup map
        let mut ci: HashMap<String, &serde_json::Value> = HashMap::new();
        for (k, v) in obj {
            ci.insert(k.to_ascii_lowercase(), v);
        }

        let regex_list: Vec<String> = ci
            .get("regexlist")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(CustomUploaderJsonPath::stringify).collect())
            .unwrap_or_default();

        let mut warnings: Vec<CustomUploaderImportWarning> = Vec::new();

        let request_url = Self::sxcu_read_text(&ci, &regex_list, "RequestURL", &mut warnings)
            .trim()
            .to_string();
        if request_url.is_empty() {
            return Err(CustomUploaderError::InvalidImportFile);
        }

        let req_method = Self::sxcu_read_text(&ci, &regex_list, "RequestMethod", &mut warnings);
        let req_type = Self::sxcu_read_text(&ci, &regex_list, "RequestType", &mut warnings);
        let method_raw = if req_method.trim().is_empty() {
            req_type.trim().to_ascii_uppercase()
        } else {
            req_method.trim().to_ascii_uppercase()
        };
        let method = if method_raw.is_empty() {
            CustomHttpMethod::Post
        } else if let Some(m) = CustomHttpMethod::from_str_tolerant(&method_raw) {
            m
        } else {
            warnings.push(CustomUploaderImportWarning::UnsupportedMethod(method_raw));
            CustomHttpMethod::Post
        };

        let headers = Self::sxcu_read_pairs(&ci, &regex_list, &raw_text, "Headers", &mut warnings);
        let query = Self::sxcu_read_pairs(&ci, &regex_list, &raw_text, "Parameters", &mut warnings);
        let arguments =
            Self::sxcu_read_pairs(&ci, &regex_list, &raw_text, "Arguments", &mut warnings);
        let file_form_name = Self::sxcu_read_text(&ci, &regex_list, "FileFormName", &mut warnings)
            .trim()
            .to_string();

        let body_raw = Self::sxcu_read_text(&ci, &regex_list, "Body", &mut warnings)
            .trim()
            .to_string();
        let multipart_default = CustomUploaderBody::Multipart {
            file_field: if file_form_name.is_empty() {
                DEFAULT_FILE_FIELD.to_string()
            } else {
                file_form_name
            },
            extra_fields: arguments.clone(),
        };

        let body = match body_raw.to_ascii_lowercase().as_str() {
            "" | "multipartformdata" => multipart_default,
            "binary" => {
                if !arguments.is_empty() {
                    warnings.push(CustomUploaderImportWarning::IgnoredField(
                        "Arguments".to_string(),
                    ));
                }
                CustomUploaderBody::Binary
            }
            "formurlencoded" | "none" => {
                warnings.push(CustomUploaderImportWarning::BodyWithoutFile(body_raw));
                CustomUploaderBody::FormUrlEncoded { fields: arguments }
            }
            _ => {
                warnings.push(CustomUploaderImportWarning::UnsupportedBody(body_raw));
                if !Self::sxcu_read_text(&ci, &regex_list, "Data", &mut warnings)
                    .trim()
                    .is_empty()
                {
                    warnings.push(CustomUploaderImportWarning::IgnoredField(
                        "Data".to_string(),
                    ));
                }
                multipart_default
            }
        };

        let response_type = Self::sxcu_read_text(&ci, &regex_list, "ResponseType", &mut warnings)
            .trim()
            .to_string();
        if !response_type.is_empty() && !response_type.eq_ignore_ascii_case("text") {
            warnings.push(CustomUploaderImportWarning::IgnoredField(
                "ResponseType".to_string(),
            ));
        }

        let response_url = Self::sxcu_extractor(&ci, &regex_list, "URL", &mut warnings)
            .unwrap_or(ResponseExtractor::PlainText);
        let thumbnail_url = Self::sxcu_extractor(&ci, &regex_list, "ThumbnailURL", &mut warnings);
        let deletion_url = Self::sxcu_extractor(&ci, &regex_list, "DeletionURL", &mut warnings);
        let error_message = Self::sxcu_extractor(&ci, &regex_list, "ErrorMessage", &mut warnings);

        let raw_name = Self::sxcu_read_text(&ci, &regex_list, "Name", &mut warnings)
            .trim()
            .to_string();
        let fb = fallback_name.trim();
        let name = if !raw_name.is_empty() {
            raw_name
        } else if !fb.is_empty() {
            fb.to_string()
        } else {
            "Imported Uploader".to_string()
        };

        let uploader = CustomUploaderDefinition {
            id: Uuid::new_v4(),
            name,
            method,
            url: request_url,
            headers,
            query,
            body,
            response_url,
            thumbnail_url,
            deletion_url,
            error_message,
            timeout: DEFAULT_TIMEOUT_SECS,
        };

        warnings.extend(Self::unsupported_token_warnings(&uploader));
        let secret_candidates = Self::secret_candidates(&uploader);

        Ok(CustomUploaderImportResult {
            uploader,
            warnings,
            secret_candidates,
        })
    }

    /// Strips any `{secret:...}` references from imported files for security.
    pub fn stripping_secret_references(value: &str) -> (String, Vec<String>) {
        let mut text = value.to_string();
        let mut removed = Vec::new();
        loop {
            let lowered = text.to_ascii_lowercase();
            let Some(start) = lowered.find("{secret:") else {
                break;
            };
            let rest = &text[start..];
            let Some(close_rel) = rest.find('}') else {
                break;
            };
            let end = start + close_rel + 1;
            removed.push(text[start..end].to_string());
            text.replace_range(start..end, "");
        }
        (text, removed)
    }

    pub fn normalized_extractor(value: &str) -> ResponseExtractor {
        let segments = CustomUploaderTemplate::parse(value);
        if let [TemplateSegment::Token { name, argument }] = segments.as_slice() {
            match (name.as_str(), argument.as_deref()) {
                ("response", None) => return ResponseExtractor::PlainText,
                ("json", Some(path)) => return ResponseExtractor::JsonPath(path.to_string()),
                ("regex", Some(pattern)) => return ResponseExtractor::Regex(pattern.to_string()),
                _ => {}
            }
        }
        ResponseExtractor::Template(value.to_string())
    }

    pub fn unsupported_token_warnings(
        uploader: &CustomUploaderDefinition,
    ) -> Vec<CustomUploaderImportWarning> {
        let req_tokens: HashSet<&str> = ["filename", "file.name", "secret"].into_iter().collect();
        let resp_tokens: HashSet<&str> = [
            "json",
            "regex",
            "response",
            "responseurl",
            "header",
            "filename",
            "file.name",
        ]
        .into_iter()
        .collect();

        let mut warnings = Vec::new();
        let mut check = |tpl: &str, field: &str, allowed: &HashSet<&str>| {
            for (name, arg) in CustomUploaderTemplate::tokens(tpl) {
                if !allowed.contains(name.as_str()) {
                    let w = CustomUploaderImportWarning::UnsupportedToken {
                        field: field.to_string(),
                        token: CustomUploaderResponseParser::token_description(
                            &name,
                            arg.as_deref(),
                        ),
                    };
                    if !warnings.contains(&w) {
                        warnings.push(w);
                    }
                }
            }
        };

        check(&uploader.url, "RequestURL", &req_tokens);
        for p in &uploader.headers {
            check(&p.value, "Headers", &req_tokens);
        }
        for p in &uploader.query {
            check(&p.value, "Parameters", &req_tokens);
        }
        match &uploader.body {
            CustomUploaderBody::Multipart { extra_fields, .. } => {
                for p in extra_fields {
                    check(&p.value, "Arguments", &req_tokens);
                }
            }
            CustomUploaderBody::FormUrlEncoded { fields } => {
                for p in fields {
                    check(&p.value, "Arguments", &req_tokens);
                }
            }
            CustomUploaderBody::Binary => {}
        }

        let response_fields: [(&str, Option<&ResponseExtractor>); 4] = [
            ("URL", Some(&uploader.response_url)),
            ("ThumbnailURL", uploader.thumbnail_url.as_ref()),
            ("DeletionURL", uploader.deletion_url.as_ref()),
            ("ErrorMessage", uploader.error_message.as_ref()),
        ];
        for (field, ex) in response_fields {
            if let Some(ResponseExtractor::Template(tpl)) = ex {
                check(tpl, field, &resp_tokens);
            }
        }
        warnings
    }

    pub fn secret_candidates(
        uploader: &CustomUploaderDefinition,
    ) -> Vec<CustomUploaderSecretCandidate> {
        let mut candidates = Vec::new();
        let mut consider = |pairs: &[KeyValue], location: SecretCandidateLocation| {
            for pair in pairs {
                if !CustomUploaderSecretCandidate::looks_like_credential(&pair.key) {
                    continue;
                }
                let trimmed = pair.value.trim();
                if trimmed.is_empty() || Self::is_only_secret_reference(trimmed) {
                    continue;
                }
                candidates.push(CustomUploaderSecretCandidate {
                    location,
                    field_name: pair.key.clone(),
                    suggested_secret_name: CustomUploaderSecretCandidate::suggested_name(
                        &uploader.name,
                        &pair.key,
                    ),
                });
            }
        };

        consider(&uploader.headers, SecretCandidateLocation::Header);
        consider(&uploader.query, SecretCandidateLocation::Query);
        match &uploader.body {
            CustomUploaderBody::Multipart { extra_fields, .. } => {
                consider(extra_fields, SecretCandidateLocation::BodyField);
            }
            CustomUploaderBody::FormUrlEncoded { fields } => {
                consider(fields, SecretCandidateLocation::BodyField);
            }
            CustomUploaderBody::Binary => {}
        }
        candidates
    }

    fn is_only_secret_reference(value: &str) -> bool {
        let segs = CustomUploaderTemplate::parse(value);
        matches!(
            segs.as_slice(),
            [TemplateSegment::Token { name, .. }] if name == "secret"
        )
    }

    /// Converts legacy ShareX `$json:path$`, `$response$`, `$regex:i,g$`, `$filename$` to `{...}` syntax.
    pub fn convert_legacy_syntax(value: &str, regex_list: &[String]) -> String {
        if !value.contains('$') {
            return value.to_string();
        }
        let re =
            Regex::new(r"\$([A-Za-z][A-Za-z.]*)(?::([^$]*))?\$").expect("valid legacy token regex");

        let mut output = String::with_capacity(value.len());
        let mut cursor = 0;

        for caps in re.captures_iter(value) {
            let full = caps.get(0).unwrap();
            output.push_str(&value[cursor..full.start()]);
            let name = caps.get(1).unwrap().as_str().to_ascii_lowercase();
            let argument = caps.get(2).map(|m| m.as_str());

            if name == "regex"
                && let Some(arg) = argument
            {
                let parts: Vec<Option<usize>> = arg
                    .split(',')
                    .map(|p| p.trim().parse::<usize>().ok())
                    .collect();
                if let Some(Some(idx)) = parts.first().copied()
                    && idx >= 1
                    && idx <= regex_list.len()
                {
                    let group = parts.get(1).copied().flatten();
                    output.push_str("{regex:");
                    output.push_str(&regex_list[idx - 1]);
                    if let Some(g) = group {
                        output.push('|');
                        output.push_str(&g.to_string());
                    }
                    output.push('}');
                } else {
                    output.push_str(&format!("{{regex:{arg}}}"));
                }
            } else if let Some(arg) = argument {
                output.push_str(&format!("{{{name}:{arg}}}"));
            } else {
                output.push_str(&format!("{{{name}}}"));
            }

            cursor = full.end();
        }
        output.push_str(&value[cursor..]);
        output
    }

    fn sxcu_strip_secrets(
        val: &str,
        field: &str,
        warnings: &mut Vec<CustomUploaderImportWarning>,
    ) -> String {
        let (stripped, removed) = Self::stripping_secret_references(val);
        for token in removed {
            let w = CustomUploaderImportWarning::RemovedSecret {
                field: field.to_string(),
                token,
            };
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        stripped
    }

    fn sxcu_read_text(
        ci: &HashMap<String, &serde_json::Value>,
        regex_list: &[String],
        key: &str,
        warnings: &mut Vec<CustomUploaderImportWarning>,
    ) -> String {
        match ci.get(&key.to_ascii_lowercase()) {
            Some(val) if !val.is_null() => {
                let s = CustomUploaderJsonPath::stringify(val);
                let converted = Self::convert_legacy_syntax(&s, regex_list);
                Self::sxcu_strip_secrets(&converted, key, warnings)
            }
            _ => String::new(),
        }
    }

    fn sxcu_read_pairs(
        ci: &HashMap<String, &serde_json::Value>,
        regex_list: &[String],
        raw_text: &str,
        key: &str,
        warnings: &mut Vec<CustomUploaderImportWarning>,
    ) -> Vec<KeyValue> {
        let Some(dict) = ci
            .get(&key.to_ascii_lowercase())
            .and_then(|v| v.as_object())
        else {
            return Vec::new();
        };
        let keys = Self::ordered_keys(dict, raw_text);
        keys.into_iter()
            .map(|name| {
                let raw_val = dict
                    .get(&name)
                    .filter(|v| !v.is_null())
                    .map(CustomUploaderJsonPath::stringify)
                    .unwrap_or_default();
                let converted = Self::convert_legacy_syntax(&raw_val, regex_list);
                let clean = Self::sxcu_strip_secrets(&converted, key, warnings);
                KeyValue::new(name, clean)
            })
            .collect()
    }

    fn sxcu_extractor(
        ci: &HashMap<String, &serde_json::Value>,
        regex_list: &[String],
        key: &str,
        warnings: &mut Vec<CustomUploaderImportWarning>,
    ) -> Option<ResponseExtractor> {
        let val = Self::sxcu_read_text(ci, regex_list, key, warnings)
            .trim()
            .to_string();
        if val.is_empty() {
            None
        } else {
            Some(Self::normalized_extractor(&val))
        }
    }

    fn ordered_keys(
        dict: &serde_json::Map<String, serde_json::Value>,
        raw_text: &str,
    ) -> Vec<String> {
        let mut keys: Vec<String> = dict.keys().cloned().collect();
        keys.sort_by_key(|k| {
            let quoted = serde_json::to_string(k).unwrap_or_else(|_| format!("\"{k}\""));
            raw_text.find(&quoted).unwrap_or(usize::MAX)
        });
        keys
    }
}

/// CloudProvider adapter backed by a [`CustomUploaderDefinition`].
pub struct CustomHttpCloudProvider {
    uploader: CustomUploaderDefinition,
    secrets: Option<Box<dyn SecretLookup>>,
    engine: CustomUploaderEngine,
}

impl CustomHttpCloudProvider {
    pub fn new(uploader: CustomUploaderDefinition, secrets: Option<Box<dyn SecretLookup>>) -> Self {
        Self {
            uploader,
            secrets,
            engine: CustomUploaderEngine::new(),
        }
    }
}

impl CloudProvider for CustomHttpCloudProvider {
    fn provider_type(&self) -> CloudProviderType {
        CloudProviderType::CustomHttp
    }

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        _expire_time: CloudExpireTime,
        _existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        self.engine.upload(
            file_path,
            &self.uploader,
            self.secrets.as_deref(),
            Some(content_type),
            progress,
        )
    }

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError> {
        Ok(CustomUploaderUrlValidator::validated_web_url(key).unwrap_or_else(|| key.to_string()))
    }

    fn delete(&self, _key: &str) -> Result<(), CloudError> {
        Ok(())
    }

    fn set_expiration(&self, _days: u32) -> Result<(), CloudError> {
        Ok(())
    }

    fn remove_expiration(&self) -> Result<(), CloudError> {
        Ok(())
    }

    fn validate(&self) -> Result<(), CloudError> {
        if self.uploader.url.trim().is_empty() {
            return Err(CustomUploaderError::InvalidRequestUrl.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sxcu_import_legacy_syntax_and_warnings() {
        let sxcu = br#"{
          "Version": "15.0.0",
          "Name": "MyHost",
          "RequestMethod": "POST",
          "RequestURL": "https://upload.example.com/api",
          "Headers": {
            "Authorization": "Bearer super-secret-token",
            "X-Leak": "{secret:EXISTING_KEY}"
          },
          "FileFormName": "file",
          "Arguments": {
            "name": "$filename$"
          },
          "RegexList": [
            "https://cdn\\.example\\.com/([A-Za-z0-9]+)"
          ],
          "URL": "$json:data.url$",
          "ThumbnailURL": "$regex:1,1$",
          "DeletionURL": "$response$"
        }"#;

        let imported = CustomUploaderSxcuImporter::import_uploader(sxcu, "Fallback").unwrap();
        assert_eq!(imported.uploader.name, "MyHost");
        assert_eq!(
            imported.uploader.response_url,
            ResponseExtractor::JsonPath("data.url".to_string())
        );
        assert_eq!(
            imported.uploader.thumbnail_url,
            Some(ResponseExtractor::Regex(
                r"https://cdn\.example\.com/([A-Za-z0-9]+)|1".to_string()
            ))
        );
        assert_eq!(
            imported.uploader.deletion_url,
            Some(ResponseExtractor::PlainText)
        );
        assert!(imported.warnings.iter().any(|w| matches!(
            w,
            CustomUploaderImportWarning::RemovedSecret { field, .. } if field == "Headers"
        )));
        assert_eq!(imported.secret_candidates.len(), 1);
        assert_eq!(imported.secret_candidates[0].field_name, "Authorization");
        assert_eq!(
            imported.secret_candidates[0].suggested_secret_name,
            "MYHOST_AUTHORIZATION"
        );
    }

    #[test]
    fn test_json_path_variants() {
        let body = br#"{
          "data": { "url": "https://cdn.example.com/1.png", "odd key": "odd-val" },
          "files": [ { "url": "https://cdn.example.com/2.png" } ]
        }"#;
        assert_eq!(
            CustomUploaderJsonPath::string_at("data.url", body).as_deref(),
            Some("https://cdn.example.com/1.png")
        );
        assert_eq!(
            CustomUploaderJsonPath::string_at("$.data.url", body).as_deref(),
            Some("https://cdn.example.com/1.png")
        );
        assert_eq!(
            CustomUploaderJsonPath::string_at("files[0].url", body).as_deref(),
            Some("https://cdn.example.com/2.png")
        );
        assert_eq!(
            CustomUploaderJsonPath::string_at(r#"data["odd key"]"#, body).as_deref(),
            Some("odd-val")
        );

        let arr = br#"[{"url": "https://cdn.example.com/0.png"}]"#;
        assert_eq!(
            CustomUploaderJsonPath::string_at("[0].url", arr).as_deref(),
            Some("https://cdn.example.com/0.png")
        );
    }

    #[test]
    fn test_regex_and_mixed_template_and_url_validation() {
        let resp = CustomUploaderResponse::new(
            200,
            HashMap::from([("X-Host".to_string(), "cdn.example.com".to_string())]),
            br#"{"id":"abc123","comment":"token:xyz-9"}"#.to_vec(),
            Some("https://cdn.example.com/done".to_string()),
        );

        let tpl = ResponseExtractor::Template(
            "https://{header:X-Host}/{json:id}/{regex:token:([a-z0-9-]+)|1}/{filename}".to_string(),
        );
        let extracted =
            CustomUploaderResponseParser::extract(&tpl, &resp, "shot.png", "URL").unwrap();
        assert_eq!(extracted, "https://cdn.example.com/abc123/xyz-9/shot.png");

        // Enforce http:// or https:// URLs
        let bad_uploader = CustomUploaderDefinition {
            url: "https://upload.example.com".to_string(),
            response_url: ResponseExtractor::PlainText,
            ..Default::default()
        };
        let js_resp =
            CustomUploaderResponse::new(200, HashMap::new(), b"javascript:alert(1)".to_vec(), None);
        let err = CustomUploaderResponseParser::extraction(&js_resp, &bad_uploader, "shot.png")
            .unwrap_err();
        assert_eq!(
            err,
            CustomUploaderError::InvalidResultUrl {
                field: "URL".to_string()
            }
        );

        let file_resp =
            CustomUploaderResponse::new(200, HashMap::new(), b"file:///etc/passwd".to_vec(), None);
        assert!(matches!(
            CustomUploaderResponseParser::extraction(&file_resp, &bad_uploader, "shot.png"),
            Err(CustomUploaderError::InvalidResultUrl { .. })
        ));
    }

    #[test]
    fn test_request_builder_secret_resolution_and_encoding() {
        let mut secrets = HashMapSecretLookup::new();
        secrets.insert("API_TOKEN", "tok+1/2=3");
        let uploader = CustomUploaderDefinition {
            name: "Demo".to_string(),
            url: "https://example.com/upload".to_string(),
            headers: vec![KeyValue::new("Authorization", "Bearer {secret:API_TOKEN}")],
            query: vec![KeyValue::new("name", "{filename}")],
            body: CustomUploaderBody::Multipart {
                file_field: "image".to_string(),
                extra_fields: vec![KeyValue::new("title", "{file.name}")],
            },
            ..Default::default()
        };

        let resolved =
            CustomUploaderRequestBuilder::resolve(&uploader, "my shot+1.png", Some(&secrets))
                .unwrap();
        assert_eq!(
            resolved.url,
            "https://example.com/upload?name=my%20shot%2B1.png"
        );
        assert_eq!(resolved.headers[0].value, "Bearer tok+1/2=3");

        // Missing secret must error instead of sending literal token
        let err = CustomUploaderRequestBuilder::resolve(&uploader, "shot.png", None).unwrap_err();
        assert_eq!(
            err,
            CustomUploaderError::UnresolvedSecret("API_TOKEN".to_string())
        );
    }

    #[test]
    fn test_engine_test_uploader_1x1_png_loopback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&raw[..end]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_length
                {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&raw);
            assert!(req.contains("POST /upload HTTP/1.1"));
            assert!(req.contains("multipart/form-data; boundary=SnapshottyBoundary-"));
            // The body must be sized: most upload servers reject (or cut short) chunked request
            // bodies, and a missing Content-Length made this test race with the client.
            assert!(content_length > 0, "request has no Content-Length:\n{req}");
            assert!(
                !req.to_ascii_lowercase().contains("transfer-encoding"),
                "request must not be chunked:\n{req}"
            );
            assert_eq!(
                raw.len(),
                header_end.unwrap() + content_length,
                "body length must equal Content-Length"
            );
            let body = r#"{"data":{"url":"https://cdn.example.com/snapshotty-test.png"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });

        let dir = tempfile::tempdir().unwrap();
        let engine = CustomUploaderEngine::with_temp_dir(dir.path().to_path_buf());
        let uploader = CustomUploaderDefinition {
            name: "LocalTest".to_string(),
            url: format!("http://127.0.0.1:{port}/upload"),
            response_url: ResponseExtractor::JsonPath("data.url".to_string()),
            ..Default::default()
        };

        let outcome = engine.test_uploader(&uploader, None);
        assert_eq!(outcome.status_code, Some(200));
        assert_eq!(
            outcome.extracted_url.as_deref(),
            Some("https://cdn.example.com/snapshotty-test.png")
        );
        assert!(outcome.error.is_none());
        handle.join().unwrap();
    }
}
