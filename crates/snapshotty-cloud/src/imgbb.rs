use crate::types::{
    CloudError, CloudExpireTime, CloudProvider, CloudProviderType, CloudUploadResult, HttpResponse,
    build_ureq_agent, execute_ureq, http_status_reason,
};
use serde::Deserialize;
use std::path::Path;
use uuid::Uuid;

/// imgbb image host provider.
/// Uploads images via `POST https://api.imgbb.com/1/upload` (<= 32 MB, `image/*` only).
pub struct ImgbbCloudProvider {
    api_key: String,
    endpoint: String,
    agent: ureq::Agent,
}

impl ImgbbCloudProvider {
    pub const DEFAULT_ENDPOINT: &'static str = "https://api.imgbb.com/1/upload";
    /// imgbb rejects files above 32 MB.
    pub const MAX_FILE_SIZE: u64 = 32 * 1024 * 1024;
    /// imgbb accepts `expiration` between 60 seconds and 180 days.
    pub const EXPIRATION_MIN_SECS: u64 = 60;
    pub const EXPIRATION_MAX_SECS: u64 = 15_552_000;
    /// Chevereto error code 100 for a missing or invalid API key.
    pub const INVALID_KEY_ERROR_CODE: i64 = 100;
    /// Chevereto error code 130 ("Empty upload source.") returned when the key is valid but no image was sent.
    pub const EMPTY_SOURCE_ERROR_CODE: i64 = 130;

    pub fn new(api_key: String) -> Self {
        Self::with_endpoint(api_key, Self::DEFAULT_ENDPOINT.to_string())
    }

    pub fn with_endpoint(api_key: String, endpoint: String) -> Self {
        Self {
            api_key,
            endpoint,
            agent: build_ureq_agent(120, 3),
        }
    }

    pub fn expiration_seconds(expire_time: CloudExpireTime) -> Option<u64> {
        expire_time
            .seconds()
            .map(|s| s.clamp(Self::EXPIRATION_MIN_SECS, Self::EXPIRATION_MAX_SECS))
    }

    pub fn make_multipart_body(
        fields: &[(&str, &str)],
        file_field: Option<&str>,
        file_name: Option<&str>,
        content_type: Option<&str>,
        file_data: Option<&[u8]>,
        boundary: &str,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        let lb = "\r\n";

        for (name, value) in fields {
            body.extend_from_slice(format!("--{boundary}{lb}").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"{lb}{lb}").as_bytes(),
            );
            body.extend_from_slice(format!("{value}{lb}").as_bytes());
        }

        if let (Some(field), Some(data)) = (file_field, file_data) {
            let safe_name = file_name.unwrap_or("image").replace(['"', '\r', '\n'], "");
            let mime = content_type.unwrap_or("application/octet-stream");
            body.extend_from_slice(format!("--{boundary}{lb}").as_bytes());
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{field}\"; filename=\"{safe_name}\"{lb}"
                )
                .as_bytes(),
            );
            body.extend_from_slice(format!("Content-Type: {mime}{lb}{lb}").as_bytes());
            body.extend_from_slice(data);
            body.extend_from_slice(lb.as_bytes());
        }

        body.extend_from_slice(format!("--{boundary}--{lb}").as_bytes());
        body
    }

    pub fn parse_response(status: u16, data: &[u8]) -> Result<ImgbbApiResponse, CloudError> {
        let decoded = serde_json::from_slice::<ImgbbApiResponse>(data).ok();
        let is_2xx = (200..300).contains(&status);
        if !is_2xx || decoded.is_none() || decoded.as_ref().and_then(|d| d.success) == Some(false) {
            if decoded
                .as_ref()
                .and_then(|d| d.error.as_ref())
                .and_then(|e| e.code)
                == Some(Self::INVALID_KEY_ERROR_CODE)
                || status == 401
                || status == 403
            {
                return Err(CloudError::InvalidCredentials);
            }
            let message = decoded
                .as_ref()
                .and_then(|d| d.error.as_ref())
                .and_then(|e| e.message.clone())
                .unwrap_or_else(|| http_status_reason(status).to_string());
            return Err(CloudError::UploadFailed {
                status_code: status,
                message,
            });
        }
        decoded.ok_or(CloudError::InvalidResponse)
    }

    pub fn interpret_validation_response(status: u16, data: &[u8]) -> Result<(), CloudError> {
        let decoded = serde_json::from_slice::<ImgbbApiResponse>(data).ok();
        if decoded
            .as_ref()
            .and_then(|d| d.error.as_ref())
            .and_then(|e| e.code)
            == Some(Self::INVALID_KEY_ERROR_CODE)
            || status == 401
            || status == 403
        {
            return Err(CloudError::InvalidCredentials);
        }

        let Some(decoded) = decoded else {
            return Err(CloudError::InvalidResponse);
        };

        let code = decoded.error.as_ref().and_then(|e| e.code);
        let message = decoded
            .error
            .as_ref()
            .and_then(|e| e.message.clone())
            .unwrap_or_default();

        if code == Some(Self::EMPTY_SOURCE_ERROR_CODE)
            || message.to_ascii_lowercase().contains("upload source")
        {
            return Ok(());
        }

        Err(CloudError::UploadFailed {
            status_code: status,
            message: if message.is_empty() {
                http_status_reason(status).to_string()
            } else {
                message
            },
        })
    }
}

impl CloudProvider for ImgbbCloudProvider {
    fn provider_type(&self) -> CloudProviderType {
        CloudProviderType::Imgbb
    }

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        expire_time: CloudExpireTime,
        _existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        if !content_type.starts_with("image/") {
            return Err(CloudError::UnsupportedFileType {
                provider: self.provider_type().display_name().to_string(),
            });
        }

        if !file_path.exists() {
            return Err(CloudError::FileNotFound(file_path.to_path_buf()));
        }

        let file_size = std::fs::metadata(file_path)?.len();
        if file_size > Self::MAX_FILE_SIZE {
            return Err(CloudError::FileTooLarge {
                provider: self.provider_type().display_name().to_string(),
                limit_bytes: Self::MAX_FILE_SIZE,
            });
        }

        let file_data = std::fs::read(file_path)?;
        let file_name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("image");
        let boundary = format!("SnapshottyBoundary-{}", Uuid::new_v4());

        let exp_str = Self::expiration_seconds(expire_time).map(|s| s.to_string());
        let mut fields: Vec<(&str, &str)> = vec![("key", &self.api_key)];
        if let Some(ref exp) = exp_str {
            fields.push(("expiration", exp.as_str()));
        }

        let body = Self::make_multipart_body(
            &fields,
            Some("image"),
            Some(file_name),
            Some(content_type),
            Some(&file_data),
            &boundary,
        );

        let headers = vec![
            (
                "Content-Type".to_string(),
                format!("multipart/form-data; boundary={boundary}"),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];

        if let Some(cb) = progress {
            cb(0.1);
        }
        let resp: HttpResponse =
            execute_ureq(&self.agent, "POST", &self.endpoint, &headers, Some(&body))?;
        if let Some(cb) = progress {
            cb(1.0);
        }

        let payload = Self::parse_response(resp.status, &resp.body)?;
        let data = payload.data.ok_or(CloudError::InvalidResponse)?;
        let public_url = data
            .url
            .filter(|u| !u.is_empty())
            .ok_or(CloudError::InvalidResponse)?;
        let id = data
            .id
            .filter(|id| !id.is_empty())
            .ok_or(CloudError::InvalidResponse)?;
        let reported_size = data.size.and_then(|s| s.as_u64()).unwrap_or(file_size);

        Ok(CloudUploadResult {
            key: id,
            public_url,
            delete_url: data.delete_url.filter(|s| !s.is_empty()),
            content_type: content_type.to_string(),
            file_size: reported_size,
        })
    }

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError> {
        Ok(format!("https://ibb.co/{key}"))
    }

    fn delete(&self, _key: &str) -> Result<(), CloudError> {
        // imgbb has no delete API; deletion happens via delete_url in browser.
        Ok(())
    }

    fn set_expiration(&self, _days: u32) -> Result<(), CloudError> {
        Ok(())
    }

    fn remove_expiration(&self) -> Result<(), CloudError> {
        Ok(())
    }

    fn validate(&self) -> Result<(), CloudError> {
        let boundary = format!("SnapshottyBoundary-{}", Uuid::new_v4());
        let body =
            Self::make_multipart_body(&[("key", &self.api_key)], None, None, None, None, &boundary);
        let headers = vec![
            (
                "Content-Type".to_string(),
                format!("multipart/form-data; boundary={boundary}"),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];

        let resp = execute_ureq(&self.agent, "POST", &self.endpoint, &headers, Some(&body))?;
        Self::interpret_validation_response(resp.status, &resp.body)
    }
}

#[derive(Debug, Deserialize)]
pub struct ImgbbApiResponse {
    pub data: Option<ImgbbImageData>,
    pub success: Option<bool>,
    pub error: Option<ImgbbApiError>,
}

#[derive(Debug, Deserialize)]
pub struct ImgbbImageData {
    pub id: Option<String>,
    pub url: Option<String>,
    pub delete_url: Option<String>,
    pub size: Option<FlexibleSize>,
}

#[derive(Debug, Deserialize)]
pub struct ImgbbApiError {
    pub message: Option<String>,
    pub code: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum FlexibleSize {
    Number(u64),
    Text(String),
}

impl FlexibleSize {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::Text(s) => s.trim().parse::<u64>().ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_imgbb_validation_code_130_and_100() {
        let code_130 = br#"{"status_code":400,"error":{"message":"Empty upload source.","code":130},"status_txt":"Bad Request"}"#;
        assert!(ImgbbCloudProvider::interpret_validation_response(400, code_130).is_ok());

        let code_100 = br#"{"status_code":400,"error":{"message":"Invalid API v1 key.","code":100},"status_txt":"Bad Request"}"#;
        assert!(matches!(
            ImgbbCloudProvider::interpret_validation_response(400, code_100),
            Err(CloudError::InvalidCredentials)
        ));
    }

    #[test]
    fn test_imgbb_upload_response_preserves_delete_url() {
        let json = br#"{
          "data": {
            "id": "2ndCYJK",
            "url": "https://i.ibb.co/w04Prt6/c1f64245afb2.gif",
            "delete_url": "https://ibb.co/2ndCYJK/670a7e48ddcb85ac340c717a41047e5c",
            "size": 42
          },
          "success": true,
          "status": 200
        }"#;
        let parsed = ImgbbCloudProvider::parse_response(200, json).unwrap();
        let data = parsed.data.unwrap();
        assert_eq!(data.id.as_deref(), Some("2ndCYJK"));
        assert_eq!(
            data.url.as_deref(),
            Some("https://i.ibb.co/w04Prt6/c1f64245afb2.gif")
        );
        assert_eq!(
            data.delete_url.as_deref(),
            Some("https://ibb.co/2ndCYJK/670a7e48ddcb85ac340c717a41047e5c")
        );
        assert_eq!(data.size.unwrap().as_u64(), Some(42));
    }

    #[test]
    fn test_imgbb_preflight_checks() {
        let provider = ImgbbCloudProvider::new("test-key".to_string());
        let dir = tempfile::tempdir().unwrap();
        let txt_file = dir.path().join("note.txt");
        std::fs::write(&txt_file, b"hello").unwrap();

        let err = provider
            .upload(&txt_file, "text/plain", CloudExpireTime::Days7, None, None)
            .unwrap_err();
        assert!(matches!(err, CloudError::UnsupportedFileType { .. }));

        assert_eq!(
            ImgbbCloudProvider::expiration_seconds(CloudExpireTime::Days7),
            Some(604_800)
        );
        assert_eq!(
            ImgbbCloudProvider::expiration_seconds(CloudExpireTime::Permanent),
            None
        );
    }
}
