use crate::aws_v4::{AwsV4Signer, LifecycleXmlParser, extract_xml_tag_text};
use crate::types::{
    CloudConfig, CloudError, CloudExpireTime, CloudProvider, CloudProviderType,
    CloudShareLinkStyle, CloudUploadResult, CloudUsageInfo, build_ureq_agent, execute_ureq,
    format_byte_count,
};
use chrono::{DateTime, Utc};
use rand::Rng;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

const BASE62_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Chunked multipart upload handler for AWS S3 and Cloudflare R2.
pub struct S3MultipartUploader {
    access_key: String,
    secret_key: String,
    region: String,
    endpoint: String,
    bucket: String,
    part_size: usize,
    agent: ureq::Agent,
}

impl S3MultipartUploader {
    /// 10 MB parts (S3 minimum is 5 MB except for the final part).
    pub const DEFAULT_PART_SIZE: usize = 10 * 1024 * 1024;
    /// Files larger than 50 MB use multipart upload.
    pub const MULTIPART_THRESHOLD: u64 = 50 * 1024 * 1024;

    pub fn new(
        access_key: String,
        secret_key: String,
        region: String,
        endpoint: String,
        bucket: String,
    ) -> Self {
        Self::with_part_size(
            access_key,
            secret_key,
            region,
            endpoint,
            bucket,
            Self::DEFAULT_PART_SIZE,
        )
    }

    pub fn with_part_size(
        access_key: String,
        secret_key: String,
        region: String,
        endpoint: String,
        bucket: String,
        part_size: usize,
    ) -> Self {
        Self {
            access_key,
            secret_key,
            region,
            endpoint: trim_trailing_slashes(&endpoint),
            bucket,
            part_size: part_size.max(1),
            agent: build_ureq_agent(120, 3),
        }
    }

    pub fn upload(
        &self,
        file_path: &Path,
        key: &str,
        content_type: &str,
        expire_time: CloudExpireTime,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        if !file_path.exists() {
            return Err(CloudError::FileNotFound(file_path.to_path_buf()));
        }
        let file_size = std::fs::metadata(file_path)?.len();
        if file_size == 0 {
            return Err(CloudError::UploadFailed {
                status_code: 400,
                message: "File is empty".to_string(),
            });
        }

        let upload_id = self.initiate_multipart_upload(key, content_type, expire_time)?;
        let total_parts = ((file_size as f64) / (self.part_size as f64)).ceil() as usize;

        let upload_result = self.upload_all_parts_and_complete(
            file_path,
            file_size,
            key,
            &upload_id,
            total_parts,
            content_type,
            progress,
        );

        if upload_result.is_err() {
            let _ = self.abort_multipart_upload(key, &upload_id);
        }

        upload_result
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_all_parts_and_complete(
        &self,
        file_path: &Path,
        file_size: u64,
        key: &str,
        upload_id: &str,
        total_parts: usize,
        content_type: &str,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        let mut file = File::open(file_path)?;
        let mut completed_parts: Vec<(usize, String)> = Vec::with_capacity(total_parts);

        for part_number in 1..=total_parts {
            let offset = ((part_number - 1) as u64) * (self.part_size as u64);
            file.seek(SeekFrom::Start(offset))?;
            let remaining = (file_size - offset) as usize;
            let to_read = remaining.min(self.part_size);
            let mut buffer = vec![0u8; to_read];
            file.read_exact(&mut buffer)?;

            let mut last_err: Option<CloudError> = None;
            let mut part_etag: Option<String> = None;

            for attempt in 0..3u32 {
                match self.upload_part(key, upload_id, part_number, &buffer) {
                    Ok(etag) => {
                        part_etag = Some(etag);
                        break;
                    }
                    Err(err) => {
                        last_err = Some(err);
                        if attempt < 2 {
                            let backoff_secs = 2u64.pow(attempt + 1);
                            std::thread::sleep(Duration::from_secs(backoff_secs));
                        }
                    }
                }
            }

            let etag = match part_etag {
                Some(t) => t,
                None => {
                    return Err(last_err.unwrap_or_else(|| CloudError::UploadFailed {
                        status_code: 500,
                        message: "Part upload failed to return ETag".to_string(),
                    }));
                }
            };

            completed_parts.push((part_number, etag));
            if let Some(cb) = progress {
                let fraction = (part_number as f64) / (total_parts as f64);
                cb(fraction.min(0.99));
            }
        }

        let public_url = self.complete_multipart_upload(key, upload_id, &completed_parts)?;
        if let Some(cb) = progress {
            cb(1.0);
        }

        Ok(CloudUploadResult {
            key: key.to_string(),
            public_url,
            delete_url: None,
            content_type: content_type.to_string(),
            file_size,
        })
    }

    pub fn initiate_multipart_upload(
        &self,
        key: &str,
        content_type: &str,
        expire_time: CloudExpireTime,
    ) -> Result<String, CloudError> {
        let trimmed_key = key.trim_start_matches('/');
        let url = format!("{}/{}/{}?uploads", self.endpoint, self.bucket, trimmed_key);
        let mut headers = vec![("Content-Type".to_string(), content_type.to_string())];
        if let Some(secs) = expire_time.seconds() {
            headers.push((
                "Cache-Control".to_string(),
                format!("public, max-age={secs}"),
            ));
        }

        let signed = AwsV4Signer::sign_request(
            "POST",
            &url,
            &headers,
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        Self::validate_status(&resp, "InitiateMultipartUpload")?;

        let xml = resp.body_text();
        extract_xml_tag_text(&xml, "UploadId")
            .map(str::to_string)
            .ok_or_else(|| CloudError::UploadFailed {
                status_code: 500,
                message: format!("Failed to parse UploadId from response: {xml}"),
            })
    }

    pub fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: usize,
        data: &[u8],
    ) -> Result<String, CloudError> {
        let trimmed_key = key.trim_start_matches('/');
        let url = format!(
            "{}/{}/{}?partNumber={part_number}&uploadId={upload_id}",
            self.endpoint, self.bucket, trimmed_key
        );
        let payload_hash = AwsV4Signer::sha256_hex(data);
        let headers = vec![("Content-Length".to_string(), data.len().to_string())];

        let signed = AwsV4Signer::sign_request(
            "PUT",
            &url,
            &headers,
            &payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            Some(data),
        )?;
        Self::validate_status(&resp, &format!("UploadPart {part_number}"))?;

        let etag = resp
            .header("etag")
            .ok_or(CloudError::InvalidResponse)?
            .trim_matches('"')
            .to_string();
        Ok(etag)
    }

    pub fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(usize, String)],
    ) -> Result<String, CloudError> {
        let trimmed_key = key.trim_start_matches('/');
        let url = format!(
            "{}/{}/{}?uploadId={upload_id}",
            self.endpoint, self.bucket, trimmed_key
        );

        let mut sorted = parts.to_vec();
        sorted.sort_by_key(|(num, _)| *num);

        let mut xml = String::from("<CompleteMultipartUpload>");
        for (num, etag) in &sorted {
            xml.push_str(&format!(
                "<Part><PartNumber>{num}</PartNumber><ETag>\"{etag}\"</ETag></Part>"
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");

        let body = xml.into_bytes();
        let payload_hash = AwsV4Signer::sha256_hex(&body);
        let headers = vec![
            ("Content-Type".to_string(), "application/xml".to_string()),
            ("Content-Length".to_string(), body.len().to_string()),
        ];

        let signed = AwsV4Signer::sign_request(
            "POST",
            &url,
            &headers,
            &payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            Some(&body),
        )?;
        Self::validate_status(&resp, "CompleteMultipartUpload")?;

        Ok(format!("{}/{}/{}", self.endpoint, self.bucket, trimmed_key))
    }

    pub fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<(), CloudError> {
        let trimmed_key = key.trim_start_matches('/');
        let url = format!(
            "{}/{}/{}?uploadId={upload_id}",
            self.endpoint, self.bucket, trimmed_key
        );

        let signed = AwsV4Signer::sign_request(
            "DELETE",
            &url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        Self::validate_status(&resp, "AbortMultipartUpload")?;
        Ok(())
    }

    /// Build the XML payload for `CompleteMultipartUpload` (exposed for testing).
    pub fn build_complete_xml(parts: &[(usize, String)]) -> String {
        let mut sorted = parts.to_vec();
        sorted.sort_by_key(|(num, _)| *num);
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (num, etag) in &sorted {
            xml.push_str(&format!(
                "<Part><PartNumber>{num}</PartNumber><ETag>\"{etag}\"</ETag></Part>"
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        xml
    }

    fn validate_status(
        resp: &crate::types::HttpResponse,
        operation: &str,
    ) -> Result<(), CloudError> {
        if (200..=299).contains(&resp.status) {
            return Ok(());
        }
        let body = resp.body_text();
        Err(CloudError::UploadFailed {
            status_code: resp.status,
            message: format!("{operation} failed: {body}"),
        })
    }
}

/// AWS S3 cloud storage provider using AWS Signature V4.
pub struct S3CloudProvider {
    access_key: String,
    secret_key: String,
    bucket: String,
    region: String,
    endpoint: String,
    custom_domain: Option<String>,
    share_link_style: CloudShareLinkStyle,
    multipart: S3MultipartUploader,
    agent: ureq::Agent,
}

impl S3CloudProvider {
    pub const LIFECYCLE_RULE_ID: &'static str = LifecycleXmlParser::RULE_ID;
    pub const OBJECT_PREFIX: &'static str = LifecycleXmlParser::OBJECT_PREFIX;
    pub const MAX_OBJECT_KEY_LENGTH: usize = 1024;

    pub fn new(config: &CloudConfig, access_key: &str, secret_key: &str) -> Self {
        Self::with_link_style(
            config,
            access_key,
            secret_key,
            CloudShareLinkStyle::Descriptive,
        )
    }

    pub fn with_link_style(
        config: &CloudConfig,
        access_key: &str,
        secret_key: &str,
        share_link_style: CloudShareLinkStyle,
    ) -> Self {
        let region = if config.region.trim().is_empty() {
            "us-east-1".to_string()
        } else {
            config.region.trim().to_string()
        };

        let endpoint = match config
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ep) => normalize_endpoint(ep),
            None => format!("https://s3.{region}.amazonaws.com"),
        };

        let multipart = S3MultipartUploader::new(
            access_key.to_string(),
            secret_key.to_string(),
            region.clone(),
            endpoint.clone(),
            config.bucket.clone(),
        );

        Self {
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            bucket: config.bucket.clone(),
            region,
            endpoint,
            custom_domain: config.custom_domain.clone(),
            share_link_style,
            multipart,
            agent: build_ureq_agent(120, 3),
        }
    }

    pub fn generate_object_key(file_name: &str, style: CloudShareLinkStyle) -> String {
        Self::generate_object_key_at(file_name, style, Utc::now().timestamp())
    }

    pub fn generate_object_key_at(
        file_name: &str,
        style: CloudShareLinkStyle,
        timestamp_secs: i64,
    ) -> String {
        let path = Path::new(file_name);
        let raw_ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let safe_ext_full = url_safe_key_part(raw_ext);
        let ext: String = safe_ext_full.chars().take(16).collect();
        let suffix = if ext.is_empty() {
            String::new()
        } else {
            format!(".{ext}")
        };

        let id = match style {
            CloudShareLinkStyle::Descriptive => {
                let raw_uuid = Uuid::new_v4().simple().to_string();
                let hex8 = &raw_uuid[..8];
                let stem = format!("{timestamp_secs}-{hex8}");
                let room = Self::MAX_OBJECT_KEY_LENGTH
                    .saturating_sub(Self::OBJECT_PREFIX.len())
                    .saturating_sub(stem.len())
                    .saturating_sub(1)
                    .saturating_sub(suffix.len());

                let base = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let safe_name = url_safe_key_part(base).to_ascii_lowercase();
                let truncated: String = safe_name.chars().take(room).collect();
                let trimmed = truncated.trim_matches(|c| c == '-' || c == '.');
                if trimmed.is_empty() {
                    stem
                } else {
                    format!("{stem}-{trimmed}")
                }
            }
            CloudShareLinkStyle::Short => {
                let mut rng = rand::thread_rng();
                (0..12)
                    .map(|_| {
                        let idx = rng.gen_range(0..BASE62_ALPHABET.len());
                        BASE62_ALPHABET[idx] as char
                    })
                    .collect()
            }
        };

        format!("{}{id}{suffix}", Self::OBJECT_PREFIX)
    }

    fn build_object_url(&self, key: &str) -> String {
        let trimmed_key = key.trim_start_matches('/');
        format!("{}/{}/{}", self.endpoint, self.bucket, trimmed_key)
    }

    fn get_lifecycle_rules_xml(&self) -> Result<Vec<String>, CloudError> {
        let url = format!("{}/{}?lifecycle", self.endpoint, self.bucket);
        let signed = AwsV4Signer::sign_request(
            "GET",
            &url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        if resp.status == 404 || resp.status == 403 {
            return Ok(Vec::new());
        }
        if !(200..=299).contains(&resp.status) {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Failed to get lifecycle config: {}", resp.body_text()),
            });
        }
        Ok(LifecycleXmlParser::parse_rules(&resp.body_text()))
    }

    fn put_lifecycle_configuration(&self, rules: &[String]) -> Result<(), CloudError> {
        let xml_body = LifecycleXmlParser::build_configuration(rules);
        let body_bytes = xml_body.as_bytes();
        let md5_b64 = AwsV4Signer::md5_base64(body_bytes);
        let payload_hash = AwsV4Signer::sha256_hex(body_bytes);

        let url = format!("{}/{}?lifecycle", self.endpoint, self.bucket);
        let headers = vec![
            ("Content-Type".to_string(), "application/xml".to_string()),
            ("Content-Length".to_string(), body_bytes.len().to_string()),
            ("Content-MD5".to_string(), md5_b64),
        ];

        let signed = AwsV4Signer::sign_request(
            "PUT",
            &url,
            &headers,
            &payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            Some(body_bytes),
        )?;
        if resp.status == 403 {
            return Ok(());
        }
        if !(200..=299).contains(&resp.status) {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: format!("Failed to set lifecycle config: {}", resp.body_text()),
            });
        }
        Ok(())
    }

    fn delete_lifecycle_configuration(&self) -> Result<(), CloudError> {
        let url = format!("{}/{}?lifecycle", self.endpoint, self.bucket);
        let signed = AwsV4Signer::sign_request(
            "DELETE",
            &url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        if (200..=299).contains(&resp.status) || resp.status == 404 || resp.status == 403 {
            return Ok(());
        }
        Err(CloudError::UploadFailed {
            status_code: resp.status,
            message: format!("Failed to delete lifecycle config: {}", resp.body_text()),
        })
    }
}

impl CloudProvider for S3CloudProvider {
    fn provider_type(&self) -> CloudProviderType {
        CloudProviderType::AwsS3
    }

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        expire_time: CloudExpireTime,
        existing_key: Option<&str>,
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
        let key = existing_key
            .map(str::to_string)
            .unwrap_or_else(|| Self::generate_object_key(file_name, self.share_link_style));

        if file_size > S3MultipartUploader::MULTIPART_THRESHOLD {
            let result =
                self.multipart
                    .upload(file_path, &key, content_type, expire_time, progress)?;
            return Ok(CloudUploadResult {
                public_url: self.generate_public_url(&key)?,
                key: result.key,
                delete_url: None,
                content_type: content_type.to_string(),
                file_size: result.file_size,
            });
        }

        let file_data = std::fs::read(file_path)?;
        let object_url = self.build_object_url(&key);
        let mut headers = vec![
            ("Content-Type".to_string(), content_type.to_string()),
            ("Content-Length".to_string(), file_size.to_string()),
        ];
        if let Some(seconds) = expire_time.seconds() {
            headers.push((
                "Cache-Control".to_string(),
                format!("public, max-age={seconds}"),
            ));
        }

        let payload_hash = AwsV4Signer::sha256_hex(&file_data);
        let signed = AwsV4Signer::sign_request(
            "PUT",
            &object_url,
            &headers,
            &payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        if let Some(cb) = progress {
            cb(0.1);
        }
        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            Some(&file_data),
        )?;
        if !(200..=299).contains(&resp.status) {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: resp.body_text(),
            });
        }
        if let Some(cb) = progress {
            cb(1.0);
        }

        Ok(CloudUploadResult {
            key: key.clone(),
            public_url: self.generate_public_url(&key)?,
            delete_url: None,
            content_type: content_type.to_string(),
            file_size,
        })
    }

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError> {
        if let Some(domain) = self
            .custom_domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let trimmed_domain = domain.trim_matches('/');
            let scheme = if trimmed_domain.starts_with("http://")
                || trimmed_domain.starts_with("https://")
            {
                ""
            } else {
                "https://"
            };
            let trimmed_key = key.trim_start_matches('/');
            return Ok(format!("{scheme}{trimmed_domain}/{trimmed_key}"));
        }
        Ok(self.build_object_url(key))
    }

    fn delete(&self, key: &str) -> Result<(), CloudError> {
        let object_url = self.build_object_url(key);
        let signed = AwsV4Signer::sign_request(
            "DELETE",
            &object_url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;

        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        if (200..=299).contains(&resp.status) || resp.status == 404 {
            return Ok(());
        }
        Err(CloudError::UploadFailed {
            status_code: resp.status,
            message: format!("Delete failed: {}", resp.body_text()),
        })
    }

    fn set_expiration(&self, days: u32) -> Result<(), CloudError> {
        let existing = self.get_lifecycle_rules_xml()?;
        let mut rules = LifecycleXmlParser::remove_snapshotty_rule(existing);
        rules.push(LifecycleXmlParser::build_rule(days));
        self.put_lifecycle_configuration(&rules)
    }

    fn remove_expiration(&self) -> Result<(), CloudError> {
        let existing = self.get_lifecycle_rules_xml()?;
        let before = existing.len();
        let remaining = LifecycleXmlParser::remove_snapshotty_rule(existing);
        if remaining.len() == before {
            return Ok(());
        }
        if remaining.is_empty() {
            self.delete_lifecycle_configuration()
        } else {
            self.put_lifecycle_configuration(&remaining)
        }
    }

    fn validate(&self) -> Result<(), CloudError> {
        let url = format!("{}/{}", self.endpoint, self.bucket);
        let signed = AwsV4Signer::sign_request(
            "HEAD",
            &url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            &self.access_key,
            &self.secret_key,
            &self.region,
            "s3",
        )?;
        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )?;
        if resp.status == 403 {
            return Err(CloudError::InvalidCredentials);
        }
        if !(200..=404).contains(&resp.status) {
            return Err(CloudError::UploadFailed {
                status_code: resp.status,
                message: "Bucket validation failed".to_string(),
            });
        }
        Ok(())
    }
}

/// Cloudflare R2 provider — thin wrapper around [`S3CloudProvider`] with `region = "auto"`.
pub struct R2CloudProvider {
    inner: S3CloudProvider,
}

impl R2CloudProvider {
    pub fn new(config: &CloudConfig, access_key: &str, secret_key: &str) -> Self {
        Self::with_link_style(
            config,
            access_key,
            secret_key,
            CloudShareLinkStyle::Descriptive,
        )
    }

    pub fn with_link_style(
        config: &CloudConfig,
        access_key: &str,
        secret_key: &str,
        share_link_style: CloudShareLinkStyle,
    ) -> Self {
        let r2_config = CloudConfig {
            provider_type: CloudProviderType::CloudflareR2,
            bucket: config.bucket.clone(),
            region: "auto".to_string(),
            endpoint: config.endpoint.clone(),
            custom_domain: config.custom_domain.clone(),
            expire_time: config.expire_time,
        };
        Self {
            inner: S3CloudProvider::with_link_style(
                &r2_config,
                access_key,
                secret_key,
                share_link_style,
            ),
        }
    }
}

impl CloudProvider for R2CloudProvider {
    fn provider_type(&self) -> CloudProviderType {
        CloudProviderType::CloudflareR2
    }

    fn upload(
        &self,
        file_path: &Path,
        content_type: &str,
        expire_time: CloudExpireTime,
        existing_key: Option<&str>,
        progress: Option<&dyn Fn(f64)>,
    ) -> Result<CloudUploadResult, CloudError> {
        self.inner
            .upload(file_path, content_type, expire_time, existing_key, progress)
    }

    fn generate_public_url(&self, key: &str) -> Result<String, CloudError> {
        self.inner.generate_public_url(key)
    }

    fn delete(&self, key: &str) -> Result<(), CloudError> {
        self.inner.delete(key)
    }

    fn set_expiration(&self, days: u32) -> Result<(), CloudError> {
        self.inner.set_expiration(days)
    }

    fn remove_expiration(&self) -> Result<(), CloudError> {
        self.inner.remove_expiration()
    }

    fn validate(&self) -> Result<(), CloudError> {
        self.inner.validate()
    }
}

// ---------------------------------------------------------------------------
// CloudUsageService (ListObjectsV2 + 10-min cache + cost calculation)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListObjectsV2Result {
    pub total_size: u64,
    pub object_count: usize,
    pub next_continuation_token: Option<String>,
}

/// Fetches and caches S3/R2 bucket usage statistics under `snapshotty/`.
pub struct CloudUsageService {
    cache: Mutex<HashMap<String, CloudUsageInfo>>,
    agent: ureq::Agent,
}

impl Default for CloudUsageService {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudUsageService {
    pub const R2_PRICE_PER_GB: f64 = 0.015;
    pub const S3_PRICE_PER_GB: f64 = 0.023;
    pub const R2_FREE_STORAGE_BYTES: u64 = 10 * 1_073_741_824; // 10 GB
    pub const S3_FREE_STORAGE_BYTES: u64 = 5 * 1_073_741_824; // 5 GB
    pub const CACHE_TTL_SECS: i64 = 10 * 60; // 10 minutes

    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            agent: build_ureq_agent(60, 3),
        }
    }

    /// Fetch bucket usage with a 10-minute in-memory cache keyed by configuration fingerprint.
    pub fn fetch_usage(
        &self,
        config: &CloudConfig,
        access_key: &str,
        secret_key: &str,
        force_refresh: bool,
    ) -> Result<CloudUsageInfo, CloudError> {
        self.fetch_usage_at(config, access_key, secret_key, force_refresh, Utc::now())
    }

    pub fn fetch_usage_at(
        &self,
        config: &CloudConfig,
        access_key: &str,
        secret_key: &str,
        force_refresh: bool,
        now: DateTime<Utc>,
    ) -> Result<CloudUsageInfo, CloudError> {
        if !config.provider_type.uses_object_storage() {
            return Err(CloudError::NotConfigured);
        }
        let fingerprint = Self::config_fingerprint(config);

        if !force_refresh
            && let Ok(guard) = self.cache.lock()
            && let Some(cached) = guard.get(&fingerprint)
        {
            let age_secs = (now - cached.fetched_at).num_seconds();
            if age_secs <= Self::CACHE_TTL_SECS {
                return Ok(cached.clone());
            }
        }

        let (endpoint, region) = Self::request_context(config);
        let (total_bytes, object_count) =
            self.list_all_objects(&config.bucket, &endpoint, &region, access_key, secret_key)?;
        let lifecycle_days =
            self.fetch_lifecycle_days(&config.bucket, &endpoint, &region, access_key, secret_key);

        let info = CloudUsageInfo {
            provider_type: config.provider_type,
            total_storage_bytes: total_bytes,
            object_count,
            lifecycle_rule_days: lifecycle_days,
            fetched_at: now,
        };

        if let Ok(mut guard) = self.cache.lock() {
            guard.insert(fingerprint, info.clone());
        }

        Ok(info)
    }

    pub fn invalidate_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
    }

    pub fn get_cached(&self, config: &CloudConfig) -> Option<CloudUsageInfo> {
        let fingerprint = Self::config_fingerprint(config);
        let guard = self.cache.lock().ok()?;
        guard.get(&fingerprint).cloned()
    }

    #[cfg(test)]
    pub(crate) fn insert_cache_for_test(&self, config: &CloudConfig, info: CloudUsageInfo) {
        let fingerprint = Self::config_fingerprint(config);
        if let Ok(mut guard) = self.cache.lock() {
            guard.insert(fingerprint, info);
        }
    }

    /// Estimate monthly storage cost using R2 ($0.015/GB, 10 GB free) vs S3 ($0.023/GB, 5 GB free).
    pub fn estimated_monthly_cost(info: &CloudUsageInfo) -> String {
        let (free_bytes, price_per_gb) = match info.provider_type {
            CloudProviderType::CloudflareR2 => (Self::R2_FREE_STORAGE_BYTES, Self::R2_PRICE_PER_GB),
            _ => (Self::S3_FREE_STORAGE_BYTES, Self::S3_PRICE_PER_GB),
        };

        if info.total_storage_bytes <= free_bytes {
            return "Free tier".to_string();
        }

        let storage_gb = (info.total_storage_bytes as f64) / 1_073_741_824.0;
        let free_gb = (free_bytes as f64) / 1_073_741_824.0;
        let billable_gb = (storage_gb - free_gb).max(0.0);
        let cost = billable_gb * price_per_gb;

        if cost < 0.01 {
            "< $0.01".to_string()
        } else {
            format!("${cost:.2}")
        }
    }

    /// Parse S3/R2 `ListObjectsV2` XML response.
    pub fn parse_list_objects_v2(xml: &str) -> ListObjectsV2Result {
        let mut total_size: u64 = 0;
        let mut object_count: usize = 0;

        let mut cursor = 0;
        while let Some(rel) = xml[cursor..].find("<Size>") {
            let start = cursor + rel + "<Size>".len();
            let Some(rel_end) = xml[start..].find("</Size>") else {
                break;
            };
            let text = xml[start..start + rel_end].trim();
            if let Ok(sz) = text.parse::<u64>() {
                total_size = total_size.saturating_add(sz);
                object_count += 1;
            }
            cursor = start + rel_end + "</Size>".len();
        }

        let next_continuation_token = extract_xml_tag_text(xml, "NextContinuationToken")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(xml_unescape);

        ListObjectsV2Result {
            total_size,
            object_count,
            next_continuation_token,
        }
    }

    fn list_all_objects(
        &self,
        bucket: &str,
        endpoint: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Result<(u64, usize), CloudError> {
        let mut total_bytes: u64 = 0;
        let mut object_count: usize = 0;
        let mut continuation_token: Option<String> = None;

        loop {
            let mut query = String::from("list-type=2&prefix=snapshotty/&max-keys=1000");
            if let Some(ref token) = continuation_token {
                query.push_str("&continuation-token=");
                query.push_str(&AwsV4Signer::uri_encode(token));
            }

            let url = format!("{endpoint}/{bucket}?{query}");
            let signed = AwsV4Signer::sign_request(
                "GET",
                &url,
                &[],
                &AwsV4Signer::sha256_hex(b""),
                access_key,
                secret_key,
                region,
                "s3",
            )?;

            let resp = execute_ureq(
                &self.agent,
                &signed.method,
                &signed.url,
                &signed.headers,
                None,
            )?;
            if resp.status == 404 {
                return Ok((0, 0));
            }
            if !(200..=299).contains(&resp.status) {
                return Err(CloudError::UploadFailed {
                    status_code: resp.status,
                    message: resp.body_text(),
                });
            }

            let parsed = Self::parse_list_objects_v2(&resp.body_text());
            total_bytes = total_bytes.saturating_add(parsed.total_size);
            object_count += parsed.object_count;
            continuation_token = parsed.next_continuation_token;
            if continuation_token.is_none() {
                break;
            }
        }

        Ok((total_bytes, object_count))
    }

    fn fetch_lifecycle_days(
        &self,
        bucket: &str,
        endpoint: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Option<u32> {
        let url = format!("{endpoint}/{bucket}?lifecycle");
        let signed = AwsV4Signer::sign_request(
            "GET",
            &url,
            &[],
            &AwsV4Signer::sha256_hex(b""),
            access_key,
            secret_key,
            region,
            "s3",
        )
        .ok()?;
        let resp = execute_ureq(
            &self.agent,
            &signed.method,
            &signed.url,
            &signed.headers,
            None,
        )
        .ok()?;
        if !(200..=299).contains(&resp.status) {
            return None;
        }
        LifecycleXmlParser::parse_expire_days(&resp.body_text())
    }

    pub fn config_fingerprint(config: &CloudConfig) -> String {
        let bucket = config.bucket.trim().to_ascii_lowercase();
        let (_, region) = Self::request_context(config);
        let endpoint = config
            .endpoint
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        format!(
            "{}|{bucket}|{}|{endpoint}",
            config.provider_type.as_str(),
            region.to_ascii_lowercase()
        )
    }

    fn request_context(config: &CloudConfig) -> (String, String) {
        let region = match config.provider_type {
            CloudProviderType::CloudflareR2 => "auto".to_string(),
            CloudProviderType::AwsS3 => {
                let r = config.region.trim();
                if r.is_empty() {
                    "us-east-1".to_string()
                } else {
                    r.to_string()
                }
            }
            _ => String::new(),
        };

        let endpoint = match config
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ep) => normalize_endpoint(ep),
            None => format!("https://s3.{region}.amazonaws.com"),
        };

        (endpoint, region)
    }

    pub fn formatted_storage(bytes: u64) -> String {
        format_byte_count(bytes)
    }
}

fn normalize_endpoint(endpoint: &str) -> String {
    let lower = endpoint.to_ascii_lowercase();
    let with_scheme = if lower.starts_with("http://") || lower.starts_with("https://") {
        endpoint.to_string()
    } else {
        format!("https://{endpoint}")
    };
    trim_trailing_slashes(&with_scheme)
}

pub(crate) fn trim_trailing_slashes(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

fn url_safe_key_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches(|c| c == '-' || c == '.').to_string()
}

fn xml_unescape(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_object_key_descriptive_length_and_prefix() {
        let long_name = format!("{}.png", "a".repeat(2000));
        let key = S3CloudProvider::generate_object_key_at(
            &long_name,
            CloudShareLinkStyle::Descriptive,
            1_700_000_000,
        );
        assert!(key.starts_with("snapshotty/1700000000-"));
        assert!(key.ends_with(".png"));
        assert!(key.len() <= S3CloudProvider::MAX_OBJECT_KEY_LENGTH);

        let unsafe_key = S3CloudProvider::generate_object_key_at(
            "My Screen#Shot?v=1 (final).jpeg",
            CloudShareLinkStyle::Descriptive,
            1_700_000_000,
        );
        assert!(unsafe_key.starts_with("snapshotty/1700000000-"));
        assert!(unsafe_key.ends_with(".jpeg"));
        assert!(!unsafe_key.contains('#'));
        assert!(!unsafe_key.contains('?'));
        assert!(!unsafe_key.contains(' '));
    }

    #[test]
    fn test_generate_object_key_short_base62() {
        let key =
            S3CloudProvider::generate_object_key("screenshot.png", CloudShareLinkStyle::Short);
        assert!(key.starts_with("snapshotty/"));
        assert!(key.ends_with(".png"));
        let without_prefix = key.strip_prefix("snapshotty/").unwrap();
        let id_part = without_prefix.strip_suffix(".png").unwrap();
        assert_eq!(id_part.len(), 12);
        assert!(id_part.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn test_list_objects_v2_xml_parsing() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>bucket</Name>
  <Prefix>snapshotty/</Prefix>
  <KeyCount>2</KeyCount>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok&amp;123</NextContinuationToken>
  <Contents><Key>snapshotty/a.png</Key><Size>1024</Size></Contents>
  <Contents><Key>snapshotty/b.mp4</Key><Size>2048</Size></Contents>
</ListBucketResult>"#;

        let parsed = CloudUsageService::parse_list_objects_v2(xml);
        assert_eq!(parsed.total_size, 3072);
        assert_eq!(parsed.object_count, 2);
        assert_eq!(parsed.next_continuation_token.as_deref(), Some("tok&123"));
    }

    #[test]
    fn test_usage_cost_and_cache_ttl() {
        let now = Utc::now();
        let r2_free = CloudUsageInfo {
            provider_type: CloudProviderType::CloudflareR2,
            total_storage_bytes: 5 * 1_073_741_824,
            object_count: 10,
            lifecycle_rule_days: Some(30),
            fetched_at: now,
        };
        assert_eq!(
            CloudUsageService::estimated_monthly_cost(&r2_free),
            "Free tier"
        );

        let r2_paid = CloudUsageInfo {
            provider_type: CloudProviderType::CloudflareR2,
            total_storage_bytes: 20 * 1_073_741_824,
            object_count: 100,
            lifecycle_rule_days: Some(30),
            fetched_at: now,
        };
        assert_eq!(CloudUsageService::estimated_monthly_cost(&r2_paid), "$0.15");

        let s3_paid = CloudUsageInfo {
            provider_type: CloudProviderType::AwsS3,
            total_storage_bytes: 15 * 1_073_741_824,
            object_count: 50,
            lifecycle_rule_days: None,
            fetched_at: now,
        };
        assert_eq!(CloudUsageService::estimated_monthly_cost(&s3_paid), "$0.23");

        let service = CloudUsageService::new();
        let cfg = CloudConfig {
            provider_type: CloudProviderType::CloudflareR2,
            bucket: "my-bucket".to_string(),
            region: "auto".to_string(),
            endpoint: Some("https://acct.r2.cloudflarestorage.com".to_string()),
            custom_domain: None,
            expire_time: CloudExpireTime::Days30,
        };
        service.insert_cache_for_test(&cfg, r2_paid.clone());
        let hit = service
            .fetch_usage_at(
                &cfg,
                "ak",
                "sk",
                false,
                now + chrono::Duration::seconds(300),
            )
            .unwrap();
        assert_eq!(hit.total_storage_bytes, r2_paid.total_storage_bytes);
        service.invalidate_cache();
        assert!(service.get_cached(&cfg).is_none());
    }
}
