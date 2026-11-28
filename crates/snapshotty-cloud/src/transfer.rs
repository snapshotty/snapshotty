use crate::types::{CloudConfig, CloudError, CloudShareLinkStyle, to_lower_hex};
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CloudCredentialTransferError {
    #[error("Passphrase must be at least {0} characters")]
    PassphraseTooShort(usize),
    #[error("Invalid cloud credential archive")]
    InvalidArchive,
    #[error("Unsupported archive schema version: {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("Unsupported archive encryption format")]
    UnsupportedArchiveFormat,
    #[error("Failed to unlock archive — wrong passphrase or corrupted file")]
    UnlockFailed,
}

impl From<CloudCredentialTransferError> for CloudError {
    fn from(err: CloudCredentialTransferError) -> Self {
        CloudError::Transfer(err.to_string())
    }
}

/// Decrypted payload inside a `.snapshottycloud` credential archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudCredentialTransferPayload {
    pub configuration: CloudConfig,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_link_style: Option<String>,
}

impl CloudCredentialTransferPayload {
    pub fn resolved_share_link_style(&self) -> Option<CloudShareLinkStyle> {
        if !self.configuration.provider_type.uses_object_storage() {
            return None;
        }
        self.share_link_style
            .as_deref()
            .and_then(CloudShareLinkStyle::from_str_value)
    }
}

/// Encrypted `.snapshottycloud` JSON envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudCredentialTransferEnvelope {
    pub schema_version: u32,
    pub algorithm: String,
    pub kdf: String,
    pub salt: String,
    pub iterations: u32,
    pub nonce: String,
    pub ciphertext: String,
    pub tag: String,
}

/// Encrypts and decrypts `.snapshottycloud` credential transfer archives using
/// AES-256-GCM and PBKDF2-SHA256 (300,000 iterations).
pub struct CloudCredentialTransferService;

impl CloudCredentialTransferService {
    pub const ARCHIVE_FILE_EXTENSION: &'static str = "snapshottycloud";
    pub const MINIMUM_PASSPHRASE_LENGTH: usize = 12;
    pub const SCHEMA_VERSION: u32 = 1;
    pub const ALGORITHM: &'static str = "AES.GCM.256";
    pub const KEY_DERIVATION: &'static str = "PBKDF2-SHA256";
    pub const KEY_LENGTH: usize = 32;
    pub const SALT_LENGTH: usize = 16;
    pub const NONCE_LENGTH: usize = 12;
    pub const ITERATION_COUNT: u32 = 300_000;
    pub const MIN_ITERATION_COUNT: u32 = 100_000;
    pub const MAX_ITERATION_COUNT: u32 = 5_000_000;

    pub fn export_archive(
        payload: &CloudCredentialTransferPayload,
        passphrase: &str,
    ) -> Result<Vec<u8>, CloudCredentialTransferError> {
        if payload.configuration.provider_type == crate::types::CloudProviderType::CustomHttp {
            return Err(CloudCredentialTransferError::UnsupportedArchiveFormat);
        }
        if passphrase.chars().count() < Self::MINIMUM_PASSPHRASE_LENGTH {
            return Err(CloudCredentialTransferError::PassphraseTooShort(
                Self::MINIMUM_PASSPHRASE_LENGTH,
            ));
        }

        let mut buffer = serde_json::to_vec(payload)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;

        let mut salt = [0u8; Self::SALT_LENGTH];
        let mut nonce_bytes = [0u8; Self::NONCE_LENGTH];
        let mut rng = rand::thread_rng();
        rng.fill_bytes(&mut salt);
        rng.fill_bytes(&mut nonce_bytes);

        let key = Self::derive_key(passphrase, &salt, Self::ITERATION_COUNT);
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let tag = cipher
            .encrypt_in_place_detached(nonce, b"", &mut buffer)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;

        let envelope = CloudCredentialTransferEnvelope {
            schema_version: Self::SCHEMA_VERSION,
            algorithm: Self::ALGORITHM.to_string(),
            kdf: Self::KEY_DERIVATION.to_string(),
            salt: BASE64_STANDARD.encode(salt),
            iterations: Self::ITERATION_COUNT,
            nonce: BASE64_STANDARD.encode(nonce_bytes),
            ciphertext: BASE64_STANDARD.encode(&buffer),
            tag: BASE64_STANDARD.encode(tag.as_slice()),
        };

        serde_json::to_vec_pretty(&envelope)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)
    }

    pub fn export_archive_to_path(
        payload: &CloudCredentialTransferPayload,
        path: &Path,
        passphrase: &str,
    ) -> Result<(), CloudError> {
        let data = Self::export_archive(payload, passphrase)?;
        std::fs::write(path, data)?;
        Ok(())
    }

    pub fn import_archive(
        archive_data: &[u8],
        passphrase: &str,
    ) -> Result<CloudCredentialTransferPayload, CloudCredentialTransferError> {
        let envelope: CloudCredentialTransferEnvelope = serde_json::from_slice(archive_data)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;

        if envelope.schema_version != Self::SCHEMA_VERSION {
            return Err(CloudCredentialTransferError::UnsupportedSchemaVersion(
                envelope.schema_version,
            ));
        }
        if envelope.algorithm != Self::ALGORITHM || envelope.kdf != Self::KEY_DERIVATION {
            return Err(CloudCredentialTransferError::UnsupportedArchiveFormat);
        }
        if !(Self::MIN_ITERATION_COUNT..=Self::MAX_ITERATION_COUNT).contains(&envelope.iterations) {
            return Err(CloudCredentialTransferError::UnsupportedArchiveFormat);
        }

        let salt = BASE64_STANDARD
            .decode(&envelope.salt)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;
        let nonce_bytes = BASE64_STANDARD
            .decode(&envelope.nonce)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;
        let mut ciphertext = BASE64_STANDARD
            .decode(&envelope.ciphertext)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;
        let tag_bytes = BASE64_STANDARD
            .decode(&envelope.tag)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;

        if nonce_bytes.len() != Self::NONCE_LENGTH || tag_bytes.len() != 16 {
            return Err(CloudCredentialTransferError::InvalidArchive);
        }

        let key = Self::derive_key(passphrase, &salt, envelope.iterations);
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|_| CloudCredentialTransferError::UnlockFailed)?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let tag = aes_gcm::Tag::from_slice(&tag_bytes);

        cipher
            .decrypt_in_place_detached(nonce, b"", &mut ciphertext, tag)
            .map_err(|_| CloudCredentialTransferError::UnlockFailed)?;

        let payload: CloudCredentialTransferPayload = serde_json::from_slice(&ciphertext)
            .map_err(|_| CloudCredentialTransferError::InvalidArchive)?;

        if payload.configuration.provider_type == crate::types::CloudProviderType::CustomHttp {
            return Err(CloudCredentialTransferError::UnsupportedArchiveFormat);
        }
        if !payload.configuration.is_valid()
            || payload.access_key.trim().is_empty()
            || (payload.configuration.provider_type != crate::types::CloudProviderType::Imgbb
                && payload.secret_key.trim().is_empty())
        {
            return Err(CloudCredentialTransferError::InvalidArchive);
        }

        Ok(payload)
    }

    pub fn import_archive_from_path(
        path: &Path,
        passphrase: &str,
    ) -> Result<CloudCredentialTransferPayload, CloudError> {
        let data = std::fs::read(path)?;
        Ok(Self::import_archive(&data, passphrase)?)
    }

    pub fn suggested_archive_file_name(payload: &CloudCredentialTransferPayload) -> String {
        let provider = payload
            .configuration
            .provider_type
            .as_str()
            .replace('_', "-");
        let bucket = Self::sanitized_file_name_component(&payload.configuration.bucket);
        format!(
            "snapshotty-cloud-{provider}-{bucket}.{}",
            Self::ARCHIVE_FILE_EXTENSION
        )
    }

    fn derive_key(passphrase: &str, salt: &[u8], iterations: u32) -> [u8; Self::KEY_LENGTH] {
        let mut key = [0u8; Self::KEY_LENGTH];
        pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, iterations, &mut key);
        key
    }

    fn sanitized_file_name_component(value: &str) -> String {
        let trimmed = value.trim();
        let replaced: String = trimmed
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch == '-' {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let mut collapsed = replaced;
        while collapsed.contains("--") {
            collapsed = collapsed.replace("--", "-");
        }
        let result = collapsed.trim_matches('-').to_string();
        if result.is_empty() {
            "bucket".to_string()
        } else {
            result
        }
    }
}

/// Optional credential protection password service using SHA-256 hash comparison.
pub struct CloudPasswordService;

impl CloudPasswordService {
    /// Hash a protection password with SHA-256 (lowercase hex).
    pub fn hash_password(password: &str) -> String {
        let digest = Sha256::digest(password.as_bytes());
        to_lower_hex(&digest)
    }

    /// Constant-time comparison of `password`'s SHA-256 digest against `stored_hash`.
    pub fn verify_password(password: &str, stored_hash: &str) -> bool {
        let computed = Self::hash_password(password);
        let a = computed.as_bytes();
        let b = stored_hash.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CloudExpireTime, CloudProviderType};

    fn sample_payload() -> CloudCredentialTransferPayload {
        CloudCredentialTransferPayload {
            configuration: CloudConfig {
                provider_type: CloudProviderType::AwsS3,
                bucket: "my-screenshots".to_string(),
                region: "us-east-1".to_string(),
                endpoint: None,
                custom_domain: Some("https://cdn.example.com".to_string()),
                expire_time: CloudExpireTime::Days30,
            },
            access_key: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            google_client_id: None,
            google_client_secret: None,
            google_refresh_token: None,
            share_link_style: Some("short".to_string()),
        }
    }

    #[test]
    fn test_snapshottycloud_roundtrip_and_wrong_passphrase() {
        let payload = sample_payload();
        let passphrase = "correct-horse-battery-staple";

        let archive = CloudCredentialTransferService::export_archive(&payload, passphrase).unwrap();
        let envelope: CloudCredentialTransferEnvelope = serde_json::from_slice(&archive).unwrap();
        assert_eq!(envelope.schema_version, 1);
        assert_eq!(envelope.algorithm, "AES.GCM.256");
        assert_eq!(envelope.kdf, "PBKDF2-SHA256");
        assert_eq!(envelope.iterations, 300_000);

        let decoded = CloudCredentialTransferService::import_archive(&archive, passphrase).unwrap();
        assert_eq!(decoded, payload);
        assert_eq!(
            decoded.resolved_share_link_style(),
            Some(CloudShareLinkStyle::Short)
        );

        let err = CloudCredentialTransferService::import_archive(&archive, "wrong-passphrase-123")
            .unwrap_err();
        assert_eq!(err, CloudCredentialTransferError::UnlockFailed);

        let short_err =
            CloudCredentialTransferService::export_archive(&payload, "too-short").unwrap_err();
        assert_eq!(
            short_err,
            CloudCredentialTransferError::PassphraseTooShort(12)
        );
    }

    #[test]
    fn test_suggested_filename_and_password_hash() {
        let payload = sample_payload();
        assert_eq!(
            CloudCredentialTransferService::suggested_archive_file_name(&payload),
            "snapshotty-cloud-aws-s3-my-screenshots.snapshottycloud"
        );

        let hash = CloudPasswordService::hash_password("secret-pass-42");
        assert_eq!(hash.len(), 64);
        assert!(CloudPasswordService::verify_password(
            "secret-pass-42",
            &hash
        ));
        assert!(!CloudPasswordService::verify_password("wrong-pass", &hash));
    }

    #[test]
    fn test_rejects_custom_http_and_out_of_range_iterations() {
        let mut custom = sample_payload();
        custom.configuration.provider_type = CloudProviderType::CustomHttp;
        assert_eq!(
            CloudCredentialTransferService::export_archive(&custom, "correct-horse-battery-staple")
                .unwrap_err(),
            CloudCredentialTransferError::UnsupportedArchiveFormat
        );

        let payload = sample_payload();
        let archive = CloudCredentialTransferService::export_archive(
            &payload,
            "correct-horse-battery-staple",
        )
        .unwrap();
        let mut envelope: CloudCredentialTransferEnvelope =
            serde_json::from_slice(&archive).unwrap();

        envelope.iterations = 5_000;
        let low_bytes = serde_json::to_vec(&envelope).unwrap();
        assert_eq!(
            CloudCredentialTransferService::import_archive(
                &low_bytes,
                "correct-horse-battery-staple"
            )
            .unwrap_err(),
            CloudCredentialTransferError::UnsupportedArchiveFormat
        );

        envelope.iterations = 10_000_000;
        let high_bytes = serde_json::to_vec(&envelope).unwrap();
        assert_eq!(
            CloudCredentialTransferService::import_archive(
                &high_bytes,
                "correct-horse-battery-staple"
            )
            .unwrap_err(),
            CloudCredentialTransferError::UnsupportedArchiveFormat
        );
    }
}
