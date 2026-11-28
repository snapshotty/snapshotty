use crate::types::{
    CloudError, CloudExpireTime, CloudProvider, CloudProviderType, CloudUploadResult, HttpResponse,
    build_ureq_agent, execute_ureq, percent_decode, percent_encode_unreserved,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

const PKCE_CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~";
const DEFAULT_FOLDER_NAME: &str = "Snapshotty";
const MULTIPART_THRESHOLD_BYTES: u64 = 5 * 1024 * 1024;
const RESUMABLE_CHUNK_SIZE: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleDriveTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct GoogleDriveTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

/// Service handling OAuth 2.0 Desktop Flow loopback (`127.0.0.1:0`) with PKCE and token refresh.
pub struct GoogleDriveOAuthService {
    token_endpoint: String,
    userinfo_endpoint: String,
    agent: ureq::Agent,
}

impl Default for GoogleDriveOAuthService {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleDriveOAuthService {
    pub const DEFAULT_AUTH_ENDPOINT: &'static str = "https://accounts.google.com/o/oauth2/v2/auth";
    pub const DEFAULT_TOKEN_ENDPOINT: &'static str = "https://oauth2.googleapis.com/token";
    pub const DEFAULT_USERINFO_ENDPOINT: &'static str =
        "https://www.googleapis.com/oauth2/v2/userinfo";
    pub const AUTH_TIMEOUT: Duration = Duration::from_secs(120);

    pub fn new() -> Self {
        Self {
            token_endpoint: Self::DEFAULT_TOKEN_ENDPOINT.to_string(),
            userinfo_endpoint: Self::DEFAULT_USERINFO_ENDPOINT.to_string(),
            agent: build_ureq_agent(60, 3),
        }
    }

    pub fn with_endpoints(token_endpoint: String, userinfo_endpoint: String) -> Self {
        Self {
            token_endpoint,
            userinfo_endpoint,
            agent: build_ureq_agent(60, 3),
        }
    }

    /// Generate a 64-character PKCE verifier and its S256 base64url challenge.
    pub fn generate_pkce() -> (String, String) {
        let mut rng = rand::thread_rng();
        let verifier: String = (0..64)
            .map(|_| {
                let idx = rng.gen_range(0..PKCE_CHARSET.len());
                PKCE_CHARSET[idx] as char
            })
            .collect();
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        (verifier, challenge)
    }

    /// Build the Google OAuth2 authorization URL with PKCE S256 parameters.
    pub fn build_authorization_url(client_id: &str, redirect_uri: &str, challenge: &str) -> String {
        let params = [
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            (
                "scope",
                "https://www.googleapis.com/auth/drive.file https://www.googleapis.com/auth/userinfo.email",
            ),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ];
        let query = params
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    percent_encode_unreserved(k),
                    percent_encode_unreserved(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        format!("{}?{query}", Self::DEFAULT_AUTH_ENDPOINT)
    }

    /// Bind an ephemeral loopback listener (`127.0.0.1:0`), invoke `open_browser(auth_url)`,
    /// capture the redirected authorization code, and exchange it for tokens.
    pub fn start_authorization<F>(
        &self,
        client_id: &str,
        client_secret: &str,
        open_browser: F,
    ) -> Result<GoogleDriveTokens, CloudError>
    where
        F: FnOnce(&str) -> Result<(), CloudError>,
    {
        let (verifier, challenge) = Self::generate_pkce();
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| CloudError::SigningFailed(format!("Local OAuth bind failed: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| CloudError::SigningFailed(format!("Could not determine local port: {e}")))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}");
        let auth_url = Self::build_authorization_url(client_id, &redirect_uri, &challenge);

        open_browser(&auth_url)?;
        let code = Self::wait_for_loopback_code(&listener, Self::AUTH_TIMEOUT)?;

        self.exchange_code_for_tokens(&code, &verifier, client_id, client_secret, &redirect_uri)
    }

    /// Wait on `listener` until a GET request delivers `?code=...` or `?error=...`, or `timeout` elapses.
    pub fn wait_for_loopback_code(
        listener: &TcpListener,
        timeout: Duration,
    ) -> Result<String, CloudError> {
        listener
            .set_nonblocking(true)
            .map_err(|e| CloudError::SigningFailed(format!("Loopback config error: {e}")))?;
        let deadline = Instant::now() + timeout;

        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Some(result) = Self::handle_loopback_connection(&mut stream) {
                        return result;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(CloudError::SigningFailed(
                            "Authorization timed out after 120 seconds".to_string(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    return Err(CloudError::SigningFailed(format!(
                        "Loopback accept failed: {err}"
                    )));
                }
            }
        }
    }

    fn handle_loopback_connection(stream: &mut TcpStream) -> Option<Result<String, CloudError>> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 8192];
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        let request = String::from_utf8_lossy(&buf[..n]);
        let first_line = request.lines().next().unwrap_or("");
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");

        if method != "GET" {
            let _ = Self::send_http_response(stream, 400, "Bad Request");
            return None;
        }
        if path.contains("favicon.ico") {
            let _ = Self::send_http_response(stream, 404, "Not Found");
            return None;
        }

        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query_params(query);

        if let Some(code) = params.get("code") {
            let _ = Self::send_http_response(stream, 200, &Self::success_html());
            return Some(Ok(code.clone()));
        }
        if let Some(err) = params.get("error") {
            let _ = Self::send_http_response(stream, 400, &Self::error_html(err));
            return Some(Err(CloudError::SigningFailed(format!(
                "Google OAuth error: {err}"
            ))));
        }

        let _ = Self::send_http_response(stream, 400, "Bad Request");
        None
    }

    fn send_http_response(stream: &mut TcpStream, status: u16, html: &str) -> std::io::Result<()> {
        let reason = if status == 200 {
            "OK"
        } else if status == 404 {
            "Not Found"
        } else {
            "Bad Request"
        };
        let body = html.as_bytes();
        let header = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    }

    pub fn exchange_code_for_tokens(
        &self,
        code: &str,
        verifier: &str,
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
    ) -> Result<GoogleDriveTokens, CloudError> {
        let form = encode_form_params(&[
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier),
        ]);
        let headers = vec![(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )];
        let resp = execute_ureq(
            &self.agent,
            "POST",
            &self.token_endpoint,
            &headers,
            Some(form.as_bytes()),
        )?;
        if resp.status != 200 {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Token exchange failed: {}", resp.body_text()),
            });
        }
        let parsed: GoogleDriveTokenResponse =
            serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
        let refresh_token = parsed.refresh_token.ok_or_else(|| {
            CloudError::SigningFailed(
                "No refresh token received. Ensure prompt=consent or access_type=offline is set."
                    .to_string(),
            )
        })?;
        Ok(GoogleDriveTokens {
            access_token: parsed.access_token,
            refresh_token,
            expires_in: parsed.expires_in,
        })
    }

    pub fn refresh_access_token(
        &self,
        refresh_token: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<GoogleDriveTokens, CloudError> {
        let form = encode_form_params(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ]);
        let headers = vec![(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )];
        let resp = execute_ureq(
            &self.agent,
            "POST",
            &self.token_endpoint,
            &headers,
            Some(form.as_bytes()),
        )?;
        if resp.status != 200 {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Token refresh failed: {}", resp.body_text()),
            });
        }
        let parsed: GoogleDriveTokenResponse =
            serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
        Ok(GoogleDriveTokens {
            access_token: parsed.access_token,
            refresh_token: parsed
                .refresh_token
                .unwrap_or_else(|| refresh_token.to_string()),
            expires_in: parsed.expires_in,
        })
    }

    pub fn fetch_user_email(&self, access_token: &str) -> Result<String, CloudError> {
        #[derive(Deserialize)]
        struct UserInfo {
            email: String,
        }
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {access_token}"),
        )];
        let resp = execute_ureq(&self.agent, "GET", &self.userinfo_endpoint, &headers, None)?;
        if resp.status != 200 {
            return Err(CloudError::InvalidResponse);
        }
        let info: UserInfo =
            serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
        Ok(info.email)
    }

    fn success_html() -> String {
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Snapshotty Authorization Successful</title>
  <style>
    body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background-color: #0d0e12; color: #f3f4f6; display: flex; align-items: center; justify-content: center; height: 100vh; margin: 0; }
    .container { background: rgba(255,255,255,0.03); border: 1px solid rgba(255,255,255,0.08); border-radius: 20px; padding: 40px; text-align: center; max-width: 400px; }
    .icon { font-size: 64px; color: #34d399; margin-bottom: 20px; }
    h1 { font-size: 24px; font-weight: 700; margin: 0 0 10px 0; }
    p { font-size: 14px; color: #9ca3af; line-height: 1.5; margin: 0; }
    .btn { display: inline-block; margin-top: 24px; background: #4f46e5; color: #fff; text-decoration: none; padding: 12px 24px; border-radius: 8px; font-weight: 600; font-size: 14px; }
  </style>
  <script>setTimeout(function() { window.location.href = "snapshotty://settings/cloud"; }, 1000);</script>
</head>
<body>
  <div class="container">
    <div class="icon">✓</div>
    <h1>Snapshotty Authorized!</h1>
    <p>Google Drive authorization was successful. You can close this browser window and return to Snapshotty to complete your setup.</p>
    <a href="snapshotty://settings/cloud" class="btn">Return to Snapshotty</a>
  </div>
</body>
</html>"#
            .to_string()
    }

    fn error_html(error: &str) -> String {
        let escaped = error
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Snapshotty Authorization Failed</title>
</head>
<body>
  <h1>Authorization Failed</h1>
  <p>Google Drive authorization failed with error: <strong>{escaped}</strong>. Please return to Snapshotty and try again.</p>
  <a href="snapshotty://settings/cloud">Return to Snapshotty</a>
</body>
</html>"#
        )
    }
}

type RefreshCallback = Box<dyn Fn(&str) + Send + Sync>;

struct TokenCache {
    access_token: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    refresh_token: String,
    folder_ids: HashMap<String, String>,
}

/// Google Drive cloud provider using Drive v3 API.
pub struct GoogleDriveCloudProvider {
    client_id: String,
    client_secret: String,
    folder_name: String,
    api_base: String,
    upload_base: String,
    oauth: GoogleDriveOAuthService,
    state: Mutex<TokenCache>,
    on_refresh_token_rotated: Option<RefreshCallback>,
    agent: ureq::Agent,
}

impl GoogleDriveCloudProvider {
    pub const DEFAULT_API_BASE: &'static str = "https://www.googleapis.com/drive/v3";
    pub const DEFAULT_UPLOAD_BASE: &'static str = "https://www.googleapis.com/upload/drive/v3";

    pub fn new(
        client_id: String,
        client_secret: String,
        refresh_token: String,
        folder_name: String,
    ) -> Self {
        let resolved_folder = if folder_name.trim().is_empty() {
            DEFAULT_FOLDER_NAME.to_string()
        } else {
            folder_name.trim().to_string()
        };
        Self {
            client_id,
            client_secret,
            folder_name: resolved_folder,
            api_base: Self::DEFAULT_API_BASE.to_string(),
            upload_base: Self::DEFAULT_UPLOAD_BASE.to_string(),
            oauth: GoogleDriveOAuthService::new(),
            state: Mutex::new(TokenCache {
                access_token: None,
                expires_at: None,
                refresh_token,
                folder_ids: HashMap::new(),
            }),
            on_refresh_token_rotated: None,
            agent: build_ureq_agent(120, 0),
        }
    }

    pub fn with_refresh_callback<F>(mut self, cb: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.on_refresh_token_rotated = Some(Box::new(cb));
        self
    }

    pub fn with_bases(
        mut self,
        api_base: String,
        upload_base: String,
        token_endpoint: String,
        userinfo_endpoint: String,
    ) -> Self {
        self.api_base = api_base.trim_end_matches('/').to_string();
        self.upload_base = upload_base.trim_end_matches('/').to_string();
        self.oauth = GoogleDriveOAuthService::with_endpoints(token_endpoint, userinfo_endpoint);
        self
    }

    pub fn map_token_refresh_failure(err: CloudError) -> CloudError {
        if let CloudError::UploadFailed { status_code, .. } = &err
            && (*status_code == 400 || *status_code == 401)
        {
            return CloudError::GoogleDriveAuthExpired;
        }
        err
    }

    fn ensure_valid_access_token(&self) -> Result<String, CloudError> {
        let refresh_token = {
            let guard = self
                .state
                .lock()
                .map_err(|_| CloudError::SigningFailed("Token state poisoned".to_string()))?;
            if let (Some(token), Some(exp)) = (&guard.access_token, guard.expires_at)
                && exp > Utc::now() + ChronoDuration::seconds(60)
            {
                return Ok(token.clone());
            }
            if guard.refresh_token.trim().is_empty() {
                return Err(CloudError::GoogleDriveAuthExpired);
            }
            guard.refresh_token.clone()
        };

        let tokens = self
            .oauth
            .refresh_access_token(&refresh_token, &self.client_id, &self.client_secret)
            .map_err(Self::map_token_refresh_failure)?;

        if tokens.refresh_token != refresh_token
            && let Some(ref cb) = self.on_refresh_token_rotated
        {
            cb(&tokens.refresh_token);
        }

        if let Ok(mut guard) = self.state.lock() {
            guard.access_token = Some(tokens.access_token.clone());
            guard.expires_at = Some(Utc::now() + ChronoDuration::seconds(tokens.expires_in as i64));
            guard.refresh_token = tokens.refresh_token;
        }

        Ok(tokens.access_token)
    }

    fn ensure_folder(&self, access_token: &str) -> Result<String, CloudError> {
        let cached = self
            .state
            .lock()
            .ok()
            .and_then(|g| g.folder_ids.get(&self.folder_name).cloned());

        if let Some(folder_id) = cached
            && self.folder_exists(&folder_id, access_token)
        {
            return Ok(folder_id);
        }

        let escaped_name = self.folder_name.replace('\'', "\\'");
        let q = format!(
            "name='{escaped_name}' and mimeType='application/vnd.google-apps.folder' and trashed=false"
        );
        let search_url = format!(
            "{}/files?q={}&fields={}&pageSize=1",
            self.api_base,
            percent_encode_unreserved(&q),
            percent_encode_unreserved("files(id)")
        );
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {access_token}"),
        )];
        let resp = execute_ureq(&self.agent, "GET", &search_url, &headers, None)?;
        if resp.status != 200 {
            return Err(CloudError::InvalidResponse);
        }

        #[derive(Deserialize)]
        struct FolderList {
            files: Vec<FolderItem>,
        }
        #[derive(Deserialize)]
        struct FolderItem {
            id: String,
        }

        let list: FolderList =
            serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
        if let Some(existing) = list.files.into_iter().next() {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .folder_ids
                    .insert(self.folder_name.clone(), existing.id.clone());
            }
            return Ok(existing.id);
        }

        // Create folder
        let create_url = format!("{}/files", self.api_base);
        let create_body = serde_json::json!({
            "name": self.folder_name,
            "mimeType": "application/vnd.google-apps.folder"
        });
        let create_bytes = serde_json::to_vec(&create_body)
            .map_err(|e| CloudError::Serialization(e.to_string()))?;
        let create_headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];

        let create_resp = execute_ureq(
            &self.agent,
            "POST",
            &create_url,
            &create_headers,
            Some(&create_bytes),
        )?;
        if create_resp.status != 200 && create_resp.status != 201 {
            return Err(CloudError::InvalidResponse);
        }

        let created: FolderItem =
            serde_json::from_slice(&create_resp.body).map_err(|_| CloudError::InvalidResponse)?;
        if let Ok(mut guard) = self.state.lock() {
            guard
                .folder_ids
                .insert(self.folder_name.clone(), created.id.clone());
        }
        Ok(created.id)
    }

    fn folder_exists(&self, folder_id: &str, access_token: &str) -> bool {
        let url = format!("{}/files/{folder_id}", self.api_base);
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {access_token}"),
        )];
        match execute_ureq(&self.agent, "GET", &url, &headers, None) {
            Ok(resp) => resp.status == 200,
            Err(_) => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn perform_multipart_upload(
        &self,
        file_path: &Path,
        content_type: &str,
        folder_id: &str,
        access_token: &str,
        existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<String, CloudError> {
        let boundary = format!("Boundary-{}", Uuid::new_v4());
        let file_data = std::fs::read(file_path)?;
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload");

        let (url, method) = match existing_key {
            Some(file_id) => (
                format!("{}/files/{file_id}?uploadType=multipart", self.upload_base),
                "PATCH",
            ),
            None => (
                format!("{}/files?uploadType=multipart", self.upload_base),
                "POST",
            ),
        };

        let metadata = if existing_key.is_none() {
            serde_json::json!({ "name": file_name, "parents": [folder_id] })
        } else {
            serde_json::json!({ "name": file_name })
        };
        let meta_bytes =
            serde_json::to_vec(&metadata).map_err(|e| CloudError::Serialization(e.to_string()))?;

        let mut body = Vec::with_capacity(meta_bytes.len() + file_data.len() + 256);
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
        body.extend_from_slice(&meta_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(&file_data);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        if let Some(cb) = progress {
            cb(0.1);
        }

        let headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
            (
                "Content-Type".to_string(),
                format!("multipart/related; boundary={boundary}"),
            ),
        ];

        let resp = execute_ureq(&self.agent, method, &url, &headers, Some(&body))?;
        if resp.status != 200 && resp.status != 201 {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Multipart upload failed: {}", resp.body_text()),
            });
        }

        #[derive(Deserialize)]
        struct UploadResp {
            id: String,
        }
        let parsed: UploadResp =
            serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
        if let Some(cb) = progress {
            cb(1.0);
        }
        Ok(parsed.id)
    }

    #[allow(clippy::too_many_arguments)]
    fn perform_resumable_upload(
        &self,
        file_path: &Path,
        file_size: u64,
        content_type: &str,
        folder_id: &str,
        access_token: &str,
        existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<String, CloudError> {
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload");

        let (url, method) = match existing_key {
            Some(file_id) => (
                format!("{}/files/{file_id}?uploadType=resumable", self.upload_base),
                "PATCH",
            ),
            None => (
                format!("{}/files?uploadType=resumable", self.upload_base),
                "POST",
            ),
        };

        let metadata = if existing_key.is_none() {
            serde_json::json!({ "name": file_name, "parents": [folder_id] })
        } else {
            serde_json::json!({ "name": file_name })
        };
        let meta_bytes =
            serde_json::to_vec(&metadata).map_err(|e| CloudError::Serialization(e.to_string()))?;

        let init_headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
            (
                "Content-Type".to_string(),
                "application/json; charset=UTF-8".to_string(),
            ),
            (
                "X-Upload-Content-Type".to_string(),
                content_type.to_string(),
            ),
            ("X-Upload-Content-Length".to_string(), file_size.to_string()),
        ];

        let init_resp = execute_ureq(&self.agent, method, &url, &init_headers, Some(&meta_bytes))?;
        if init_resp.status != 200 && init_resp.status != 201 {
            return Err(CloudError::InvalidResponse);
        }
        let session_url = init_resp
            .header("location")
            .ok_or(CloudError::InvalidResponse)?
            .to_string();

        let mut file = File::open(file_path)?;
        let mut bytes_uploaded: u64 = 0;

        while bytes_uploaded < file_size {
            let remaining = file_size - bytes_uploaded;
            let chunk_len = remaining.min(RESUMABLE_CHUNK_SIZE as u64) as usize;
            file.seek(SeekFrom::Start(bytes_uploaded))?;
            let mut chunk = vec![0u8; chunk_len];
            file.read_exact(&mut chunk)?;

            let range_end = bytes_uploaded + (chunk_len as u64) - 1;
            let chunk_headers = vec![
                (
                    "Authorization".to_string(),
                    format!("Bearer {access_token}"),
                ),
                ("Content-Length".to_string(), chunk_len.to_string()),
                (
                    "Content-Range".to_string(),
                    format!("bytes {bytes_uploaded}-{range_end}/{file_size}"),
                ),
            ];

            let resp = execute_ureq(
                &self.agent,
                "PUT",
                &session_url,
                &chunk_headers,
                Some(&chunk),
            )?;
            bytes_uploaded += chunk_len as u64;
            if let Some(cb) = progress {
                cb((bytes_uploaded as f64) / (file_size as f64));
            }

            if bytes_uploaded == file_size {
                if resp.status != 200 && resp.status != 201 {
                    return Err(CloudError::UploadFailed {
                        status_code: resp.status,
                        message: format!(
                            "Resumable upload final chunk failed: {}",
                            resp.body_text()
                        ),
                    });
                }
                #[derive(Deserialize)]
                struct UploadResp {
                    id: String,
                }
                let parsed: UploadResp =
                    serde_json::from_slice(&resp.body).map_err(|_| CloudError::InvalidResponse)?;
                return Ok(parsed.id);
            } else if resp.status != 308 {
                return Err(CloudError::UploadFailed {
                    status_code: resp.status,
                    message: format!("Resumable upload chunk failed: {}", resp.body_text()),
                });
            }
        }

        Err(CloudError::InvalidResponse)
    }

    fn set_file_public_permission(
        &self,
        file_id: &str,
        access_token: &str,
    ) -> Result<(), CloudError> {
        let url = format!("{}/files/{file_id}/permissions", self.api_base);
        let body = serde_json::json!({
            "role": "reader",
            "type": "anyone"
        });
        let body_bytes =
            serde_json::to_vec(&body).map_err(|e| CloudError::Serialization(e.to_string()))?;
        let headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];

        let resp: HttpResponse =
            execute_ureq(&self.agent, "POST", &url, &headers, Some(&body_bytes))?;
        if resp.status != 200 && resp.status != 201 {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: "Failed to share file on Google Drive".to_string(),
            });
        }
        Ok(())
    }
}

impl CloudProvider for GoogleDriveCloudProvider {
    fn provider_type(&self) -> CloudProviderType {
        CloudProviderType::GoogleDrive
    }

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        _expire_time: CloudExpireTime,
        existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        if !file_path.exists() {
            return Err(CloudError::FileNotFound(file_path.to_path_buf()));
        }
        let file_size = std::fs::metadata(file_path)?.len();
        let access_token = self.ensure_valid_access_token()?;
        let folder_id = self.ensure_folder(&access_token)?;

        let file_id = if file_size <= MULTIPART_THRESHOLD_BYTES {
            self.perform_multipart_upload(
                file_path,
                content_type,
                &folder_id,
                &access_token,
                existing_key,
                progress,
            )?
        } else {
            self.perform_resumable_upload(
                file_path,
                file_size,
                content_type,
                &folder_id,
                &access_token,
                existing_key,
                progress,
            )?
        };

        self.set_file_public_permission(&file_id, &access_token)?;
        let public_url = self.generate_public_url(&file_id)?;

        Ok(CloudUploadResult {
            key: file_id,
            public_url,
            delete_url: None,
            content_type: content_type.to_string(),
            file_size,
        })
    }

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError> {
        Ok(format!("https://drive.google.com/file/d/{key}/view"))
    }

    fn delete(&self, key: &str) -> Result<(), CloudError> {
        let access_token = self.ensure_valid_access_token()?;
        let url = format!("{}/files/{key}", self.api_base);
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {access_token}"),
        )];
        let resp = execute_ureq(&self.agent, "DELETE", &url, &headers, None)?;
        if resp.status == 204 || resp.status == 404 {
            return Ok(());
        }
        Err(CloudError::UploadFailed {
            status_code: resp.status,
            message: "Failed to delete file from Google Drive".to_string(),
        })
    }

    fn set_expiration(&self, _days: u32) -> Result<(), CloudError> {
        Ok(())
    }

    fn remove_expiration(&self) -> Result<(), CloudError> {
        Ok(())
    }

    fn validate(&self) -> Result<(), CloudError> {
        let access_token = self.ensure_valid_access_token()?;
        let url = format!("{}/files?pageSize=1", self.api_base);
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {access_token}"),
        )];
        let resp = execute_ureq(&self.agent, "GET", &url, &headers, None)?;
        if resp.status != 200 {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Validation failed: {}", resp.body_text()),
            });
        }
        Ok(())
    }
}

fn encode_form_params(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                percent_encode_unreserved(k),
                percent_encode_unreserved(v)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pkce_generation_and_loopback_listener() {
        let (verifier, challenge) = GoogleDriveOAuthService::generate_pkce();
        assert_eq!(verifier.len(), 64);
        assert!(verifier.bytes().all(|b| PKCE_CHARSET.contains(&b)));
        assert!(!challenge.contains('='));
        assert!(!challenge.contains('+'));
        assert!(!challenge.contains('/'));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            stream
                .write_all(b"GET /?code=test-auth-code-123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            let _ = stream.read_to_string(&mut resp);
            assert!(resp.contains("200 OK"));
            assert!(resp.contains("Snapshotty Authorized!"));
        });

        let code =
            GoogleDriveOAuthService::wait_for_loopback_code(&listener, Duration::from_secs(5))
                .unwrap();
        assert_eq!(code, "test-auth-code-123");
        handle.join().unwrap();
    }

    #[test]
    fn test_token_refresh_failure_mapping() {
        assert!(matches!(
            GoogleDriveCloudProvider::map_token_refresh_failure(CloudError::UploadFailed {
                status_code: 400,
                message: "invalid_grant".into()
            }),
            CloudError::GoogleDriveAuthExpired
        ));
        assert!(matches!(
            GoogleDriveCloudProvider::map_token_refresh_failure(CloudError::UploadFailed {
                status_code: 503,
                message: "unavailable".into()
            }),
            CloudError::UploadFailed {
                status_code: 503,
                ..
            }
        ));
    }
}
