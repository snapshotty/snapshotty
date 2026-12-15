use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Supported cloud storage provider types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CloudProviderType {
    #[serde(rename = "aws_s3")]
    AwsS3,
    #[serde(rename = "cloudflare_r2")]
    CloudflareR2,
    #[serde(rename = "google_drive")]
    GoogleDrive,
    #[serde(rename = "imgbb")]
    Imgbb,
    #[serde(rename = "custom_http")]
    CustomHttp,
}

impl CloudProviderType {
    pub const ALL: [CloudProviderType; 5] = [
        CloudProviderType::AwsS3,
        CloudProviderType::CloudflareR2,
        CloudProviderType::GoogleDrive,
        CloudProviderType::Imgbb,
        CloudProviderType::CustomHttp,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwsS3 => "aws_s3",
            Self::CloudflareR2 => "cloudflare_r2",
            Self::GoogleDrive => "google_drive",
            Self::Imgbb => "imgbb",
            Self::CustomHttp => "custom_http",
        }
    }

    pub fn from_str_value(raw: &str) -> Option<Self> {
        match raw.trim() {
            "aws_s3" => Some(Self::AwsS3),
            "cloudflare_r2" => Some(Self::CloudflareR2),
            "google_drive" => Some(Self::GoogleDrive),
            "imgbb" => Some(Self::Imgbb),
            "custom_http" => Some(Self::CustomHttp),
            _ => None,
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::AwsS3 => "AWS S3",
            Self::CloudflareR2 => "Cloudflare R2",
            Self::GoogleDrive => "Google Drive",
            Self::Imgbb => "imgbb",
            Self::CustomHttp => "Custom HTTP",
        }
    }

    /// True for providers backed by S3-compatible object storage (lifecycle rules, usage scan, object keys).
    pub fn uses_object_storage(&self) -> bool {
        matches!(self, Self::AwsS3 | Self::CloudflareR2)
    }

    /// False for providers that store nothing in the cloud credential store (custom uploaders).
    pub fn uses_cloud_credentials(&self) -> bool {
        !matches!(self, Self::CustomHttp)
    }

    /// False for hosts with no delete API (imgbb, custom HTTP).
    pub fn supports_remote_delete(&self) -> bool {
        matches!(self, Self::AwsS3 | Self::CloudflareR2 | Self::GoogleDrive)
    }
}

/// Expiration time options for uploaded files.
/// Aligned with AWS S3 / Cloudflare R2 lifecycle rule granularity (days).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CloudExpireTime {
    #[serde(rename = "1d")]
    Days1,
    #[serde(rename = "3d")]
    Days3,
    #[serde(rename = "7d")]
    #[default]
    Days7,
    #[serde(rename = "14d")]
    Days14,
    #[serde(rename = "30d")]
    Days30,
    #[serde(rename = "60d")]
    Days60,
    #[serde(rename = "90d")]
    Days90,
    #[serde(rename = "permanent")]
    Permanent,
}

impl CloudExpireTime {
    pub const ALL: [CloudExpireTime; 8] = [
        CloudExpireTime::Days1,
        CloudExpireTime::Days3,
        CloudExpireTime::Days7,
        CloudExpireTime::Days14,
        CloudExpireTime::Days30,
        CloudExpireTime::Days60,
        CloudExpireTime::Days90,
        CloudExpireTime::Permanent,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Days1 => "1d",
            Self::Days3 => "3d",
            Self::Days7 => "7d",
            Self::Days14 => "14d",
            Self::Days30 => "30d",
            Self::Days60 => "60d",
            Self::Days90 => "90d",
            Self::Permanent => "permanent",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Days1 => "1 Day",
            Self::Days3 => "3 Days",
            Self::Days7 => "7 Days",
            Self::Days14 => "14 Days",
            Self::Days30 => "30 Days",
            Self::Days60 => "60 Days",
            Self::Days90 => "90 Days",
            Self::Permanent => "Permanent",
        }
    }

    /// Number of days for S3/R2 lifecycle Expiration.Days, None for permanent.
    pub fn days(&self) -> Option<u32> {
        match self {
            Self::Days1 => Some(1),
            Self::Days3 => Some(3),
            Self::Days7 => Some(7),
            Self::Days14 => Some(14),
            Self::Days30 => Some(30),
            Self::Days60 => Some(60),
            Self::Days90 => Some(90),
            Self::Permanent => None,
        }
    }

    /// Duration in seconds, None for permanent. Used for local expiration checks and Cache-Control.
    pub fn seconds(&self) -> Option<u64> {
        self.days().map(|d| u64::from(d) * 86_400)
    }

    pub fn is_permanent(&self) -> bool {
        *self == Self::Permanent
    }

    pub fn from_str_value(raw: &str) -> Option<Self> {
        match raw.trim() {
            "1d" => Some(Self::Days1),
            "3d" => Some(Self::Days3),
            "7d" => Some(Self::Days7),
            "14d" => Some(Self::Days14),
            "30d" => Some(Self::Days30),
            "60d" => Some(Self::Days60),
            "90d" => Some(Self::Days90),
            "permanent" => Some(Self::Permanent),
            _ => None,
        }
    }

    /// Decode legacy hour/minute values by mapping to the nearest day-based option.
    pub fn from_legacy_str(raw: &str) -> Self {
        match raw.trim() {
            "15m" | "30m" | "1h" | "2h" | "3h" | "5h" | "8h" | "12h" => Self::Days1,
            "5d" => Self::Days7,
            "15d" => Self::Days14,
            "24d" => Self::Days30,
            other => Self::from_str_value(other).unwrap_or(Self::Days7),
        }
    }
}

/// How new S3 and R2 uploads are named, which determines what a share link shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CloudShareLinkStyle {
    #[serde(rename = "descriptive")]
    #[default]
    Descriptive,
    #[serde(rename = "short")]
    Short,
}

impl CloudShareLinkStyle {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Descriptive => "descriptive",
            Self::Short => "short",
        }
    }

    pub fn from_str_value(raw: &str) -> Option<Self> {
        match raw.trim() {
            "descriptive" => Some(Self::Descriptive),
            "short" => Some(Self::Short),
            _ => None,
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Descriptive => "Descriptive",
            Self::Short => "Short",
        }
    }
}

/// Non-sensitive cloud storage configuration metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfig {
    #[serde(alias = "provider_type")]
    pub provider_type: CloudProviderType,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default, alias = "custom_domain")]
    pub custom_domain: Option<String>,
    #[serde(default, alias = "expire_time")]
    pub expire_time: CloudExpireTime,
}

impl CloudConfig {
    /// Validate that required non-secret fields are present for the selected provider.
    pub fn is_valid(&self) -> bool {
        match self.provider_type {
            CloudProviderType::AwsS3 => {
                !self.bucket.trim().is_empty() && !self.region.trim().is_empty()
            }
            CloudProviderType::CloudflareR2 => {
                !self.bucket.trim().is_empty()
                    && !self.endpoint.as_deref().unwrap_or("").trim().is_empty()
            }
            CloudProviderType::GoogleDrive
            | CloudProviderType::Imgbb
            | CloudProviderType::CustomHttp => true,
        }
    }

    /// Mask the configured endpoint host for safe UI display.
    pub fn masked_endpoint(&self) -> String {
        let Some(endpoint) = self
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return "••••••••".to_string();
        };

        let Some(parsed) = parse_http_url(endpoint) else {
            if endpoint.chars().count() <= 12 {
                return "••••••••".to_string();
            }
            let prefix: String = endpoint.chars().take(8).collect();
            let suffix: String = endpoint
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return format!("{prefix}••••{suffix}");
        };

        let parts: Vec<&str> = parsed.host.split('.').collect();
        if parts.len() >= 2 {
            let subdomain = parts[0];
            let domain_suffix = parts[1..].join(".");
            let masked_sub = if subdomain.chars().count() > 8 {
                let prefix: String = subdomain.chars().take(4).collect();
                let suffix: String = subdomain
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("{prefix}••••{suffix}")
            } else {
                "••••••••".to_string()
            };
            return format!("{}://{masked_sub}.{domain_suffix}", parsed.scheme);
        }

        format!("{}://{}", parsed.scheme, parsed.host)
    }
}

/// Secret credentials for cloud storage providers.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudCredentials {
    #[serde(default)]
    pub access_key: String,
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub google_refresh_token: Option<String>,
    #[serde(default)]
    pub google_client_id: Option<String>,
    #[serde(default)]
    pub google_client_secret: Option<String>,
    #[serde(default)]
    pub imgbb_api_key: Option<String>,
}

impl CloudCredentials {
    /// Masked representation of `access_key` for display (e.g. `AKIA••••WXYZ`).
    pub fn masked_access_key(&self) -> String {
        let count = self.access_key.chars().count();
        if count <= 8 {
            return "••••••••".to_string();
        }
        let prefix: String = self.access_key.chars().take(4).collect();
        let suffix: String = self
            .access_key
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{prefix}••••{suffix}")
    }
}

impl fmt::Debug for CloudCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudCredentials")
            .field("access_key", &self.masked_access_key())
            .field("secret_key", &"[REDACTED]")
            .field(
                "google_refresh_token",
                &self.google_refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "google_client_id",
                &self.google_client_id.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "google_client_secret",
                &self.google_client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "imgbb_api_key",
                &self.imgbb_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Result of a successful cloud upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudUploadResult {
    pub key: String,
    pub public_url: String,
    pub delete_url: Option<String>,
    pub content_type: String,
    pub file_size: u64,
}

/// Snapshot of cloud bucket usage statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudUsageInfo {
    #[serde(alias = "provider_type")]
    pub provider_type: CloudProviderType,
    #[serde(alias = "total_storage_bytes")]
    pub total_storage_bytes: u64,
    #[serde(alias = "object_count")]
    pub object_count: usize,
    /// Active lifecycle rule expiration days for `snapshotty/` prefix, None if unset.
    #[serde(default, alias = "lifecycle_rule_days")]
    pub lifecycle_rule_days: Option<u32>,
    #[serde(alias = "fetched_at")]
    pub fetched_at: DateTime<Utc>,
}

impl CloudUsageInfo {
    /// Human-readable storage size (e.g. `12.5 MB`).
    pub fn formatted_storage(&self) -> String {
        format_byte_count(self.total_storage_bytes)
    }
}

/// Errors that can occur during cloud operations.
#[derive(Debug, Error)]
pub enum CloudError {
    #[error("Cloud storage is not configured")]
    NotConfigured,
    #[error("Invalid cloud credentials")]
    InvalidCredentials,
    #[error("Google Drive authorization has expired; please reconnect")]
    GoogleDriveAuthExpired,
    #[error("Upload failed (HTTP {status_code}): {message}")]
    UploadFailed { status_code: u16, message: String },
    #[error("Network error: {0}")]
    NetworkError(String),
    #[error("File not found: {}", .0.display())]
    FileNotFound(PathBuf),
    #[error("Request signing failed: {0}")]
    SigningFailed(String),
    #[error("Invalid response from cloud provider")]
    InvalidResponse,
    #[error("Keychain error: {0}")]
    KeychainError(String),
    #[error("Unsupported file type for {provider}")]
    UnsupportedFileType { provider: String },
    #[error("File exceeds {provider} size limit ({} bytes)", limit_bytes)]
    FileTooLarge { provider: String, limit_bytes: u64 },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(String),
    #[error("{0}")]
    CustomUploader(String),
    #[error("{0}")]
    Transfer(String),
}

/// Strategy interface for cloud storage operations.
pub trait CloudProvider: Send + Sync {
    fn provider_type(&self) -> CloudProviderType;

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        expire_time: CloudExpireTime,
        existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError>;

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError>;

    fn delete(&self, key: &str) -> Result<(), CloudError>;

    fn set_expiration(&self, days: u32) -> Result<(), CloudError>;

    fn remove_expiration(&self) -> Result<(), CloudError>;

    fn validate(&self) -> Result<(), CloudError>;
}

/// Infer MIME content type from a local file's extension.
pub fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        Some("tiff" | "tif") => "image/tiff",
        Some("bmp") => "image/bmp",
        Some("mov") => "video/quicktime",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Format a byte count using decimal units (matching macOS `ByteCountFormatter` `.file` style).
pub fn format_byte_count(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    const TB: f64 = 1_000_000_000_000.0;

    let b = bytes as f64;
    if bytes == 0 {
        "Zero KB".to_string()
    } else if b < KB {
        format!("{bytes} bytes")
    } else if b < MB {
        format!("{:.0} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else if b < TB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.2} TB", b / TB)
    }
}

// ---------------------------------------------------------------------------
// Internal HTTP & URL helpers shared across providers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub query: Option<String>,
}

impl ParsedUrl {
    pub fn host_header(&self) -> String {
        match self.port {
            Some(port)
                if !((self.scheme.eq_ignore_ascii_case("http") && port == 80)
                    || (self.scheme.eq_ignore_ascii_case("https") && port == 443)) =>
            {
                if self.host.contains(':') && !self.host.starts_with('[') {
                    format!("[{}]:{port}", self.host)
                } else {
                    format!("{}:{port}", self.host)
                }
            }
            _ => {
                if self.host.contains(':') && !self.host.starts_with('[') {
                    format!("[{}]", self.host)
                } else {
                    self.host.clone()
                }
            }
        }
    }
}

pub(crate) fn parse_http_url(raw: &str) -> Option<ParsedUrl> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return None;
    }

    // Strip fragment if present
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority_and_path, query) = match without_fragment.split_once('?') {
        Some((before, q)) => (before, Some(q.to_string())),
        None => (without_fragment, None),
    };

    let (authority, path) = match authority_and_path.split_once('/') {
        Some((auth, p)) => (auth, format!("/{p}")),
        None => (authority_and_path, String::new()),
    };

    if authority.is_empty() {
        return None;
    }
    // Reject userinfo if unexpected or strip userinfo? Keep simple check:
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        let h = &host_port[1..close];
        let after = &host_port[close + 1..];
        let p = if let Some(port_str) = after.strip_prefix(':') {
            Some(port_str.parse::<u16>().ok()?)
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (h.to_string(), p)
    } else if let Some((h, port_str)) = host_port.rsplit_once(':') {
        if h.contains(':') || h.is_empty() {
            return None;
        }
        let p = port_str.parse::<u16>().ok()?;
        (h.to_string(), Some(p))
    } else {
        (host_port.to_string(), None)
    };

    if host.is_empty() {
        return None;
    }

    Some(ParsedUrl {
        scheme: scheme_lower,
        host,
        port,
        path,
        query,
    })
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn percent_encode_unreserved(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

pub(crate) fn percent_encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

pub(crate) fn to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub url: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub(crate) fn build_ureq_agent(timeout_secs: u64, redirects: u32) -> ureq::Agent {
    snapshotty_core::http::agent_builder()
        .timeout(std::time::Duration::from_secs(timeout_secs.max(1)))
        .redirects(redirects)
        .build()
}

pub(crate) fn execute_ureq(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<HttpResponse, CloudError> {
    let mut req = agent.request(method, url);
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        req = req.set(k, v);
    }

    let result = match body {
        Some(bytes) => req.send_bytes(bytes),
        None => req.call(),
    };

    match result {
        Ok(resp) => read_ureq_response(resp),
        Err(ureq::Error::Status(_, resp)) => read_ureq_response(resp),
        Err(ureq::Error::Transport(transport)) => {
            Err(CloudError::NetworkError(transport.to_string()))
        }
    }
}

pub(crate) fn execute_ureq_reader<R: std::io::Read>(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    reader: R,
) -> Result<HttpResponse, CloudError> {
    let mut req = agent.request(method, url);
    for (k, v) in headers {
        // Unlike `execute_ureq` (which sends a slice ureq can measure), a reader has no known size:
        // keep the caller's Content-Length, otherwise ureq falls back to chunked encoding, which many
        // upload servers reject or cut short.
        if k.eq_ignore_ascii_case("host") {
            continue;
        }
        req = req.set(k, v);
    }

    match req.send(reader) {
        Ok(resp) => read_ureq_response(resp),
        Err(ureq::Error::Status(_, resp)) => read_ureq_response(resp),
        Err(ureq::Error::Transport(transport)) => {
            Err(CloudError::NetworkError(transport.to_string()))
        }
    }
}

fn read_ureq_response(resp: ureq::Response) -> Result<HttpResponse, CloudError> {
    let status = resp.status();
    let final_url = resp.get_url().to_string();
    let mut headers = Vec::new();
    for name in resp.headers_names() {
        if let Some(val) = resp.header(&name) {
            headers.push((name.to_ascii_lowercase(), val.to_string()));
        }
    }
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut body)
        .map_err(|e| CloudError::NetworkError(e.to_string()))?;

    Ok(HttpResponse {
        status,
        headers,
        body,
        url: final_url,
    })
}

pub(crate) fn http_status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "HTTP Error",
    }
}
