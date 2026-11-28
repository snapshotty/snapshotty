use chrono::{DateTime, Duration, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use snapshotty_core::SnapshottyPaths;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use uuid::Uuid;

use crate::database::{DatabaseManager, DbError, Result, format_utc, parse_utc};

/// Supported cloud storage provider types.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudProviderType {
    AwsS3,
    CloudflareR2,
    GoogleDrive,
    Imgbb,
    CustomHttp,
}

impl CloudProviderType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwsS3 => "aws_s3",
            Self::CloudflareR2 => "cloudflare_r2",
            Self::GoogleDrive => "google_drive",
            Self::Imgbb => "imgbb",
            Self::CustomHttp => "custom_http",
        }
    }

    pub fn uses_object_storage(&self) -> bool {
        matches!(self, Self::AwsS3 | Self::CloudflareR2)
    }

    pub fn uses_cloud_credentials(&self) -> bool {
        !matches!(self, Self::CustomHttp)
    }

    pub fn supports_remote_delete(&self) -> bool {
        matches!(self, Self::AwsS3 | Self::CloudflareR2 | Self::GoogleDrive)
    }
}

impl fmt::Display for CloudProviderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CloudProviderType {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "aws_s3" => Ok(Self::AwsS3),
            "cloudflare_r2" => Ok(Self::CloudflareR2),
            "google_drive" => Ok(Self::GoogleDrive),
            "imgbb" => Ok(Self::Imgbb),
            "custom_http" => Ok(Self::CustomHttp),
            other => Err(DbError::IntegrityCheckFailed(format!(
                "unknown cloud provider type: {other}"
            ))),
        }
    }
}

/// Record of a file uploaded to cloud storage, persisted locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudUploadRecord {
    pub id: Uuid,
    pub file_name: String,
    pub public_url: String,
    pub key: String,
    pub file_size: u64,
    pub uploaded_at: DateTime<Utc>,
    pub provider_type: CloudProviderType,
    pub expire_days: Option<u32>,
    pub content_type: Option<String>,
    pub delete_url: Option<String>,
}

impl CloudUploadRecord {
    /// Whether this upload has expired relative to `now` based on `expire_days`.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        let Some(days) = self.expire_days else {
            return false;
        };
        now > self.uploaded_at + Duration::days(i64::from(days))
    }

    /// Whether the uploaded file is an image type based on `content_type` or extension fallback.
    pub fn is_image_type(&self) -> bool {
        if let Some(ct) = &self.content_type {
            return ct.starts_with("image/");
        }
        let ext = Path::new(&self.file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "heic"
                | "heif"
                | "avif"
                | "gif"
                | "tiff"
                | "tif"
                | "bmp"
        )
    }

    /// Local thumbnail path in app data if the thumbnail file exists.
    pub fn thumbnail_path(&self, paths: &SnapshottyPaths) -> Option<PathBuf> {
        let candidate = paths
            .cloud_thumbnails_dir()
            .join(format!("{}.jpg", self.id));
        candidate.exists().then_some(candidate)
    }
}

/// Persistent SQLite store for cloud upload history records.
#[derive(Debug, Clone)]
pub struct CloudUploadHistoryStore {
    db: DatabaseManager,
}

impl CloudUploadHistoryStore {
    pub fn new(db: DatabaseManager) -> Self {
        Self { db }
    }

    pub fn insert(&self, record: &CloudUploadRecord) -> Result<()> {
        let id = record.id.to_string();
        let file_size = i64::try_from(record.file_size).unwrap_or(i64::MAX);
        let uploaded_at = format_utc(record.uploaded_at);
        let provider_type = record.provider_type.as_str();
        let expire_days = record.expire_days.map(i64::from);

        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO cloud_upload_records (
                    id, file_name, public_url, key, file_size, uploaded_at,
                    provider_type, expire_days, content_type, delete_url
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    record.file_name,
                    record.public_url,
                    record.key,
                    file_size,
                    uploaded_at,
                    provider_type,
                    expire_days,
                    record.content_type,
                    record.delete_url,
                ],
            )?;
            Ok(())
        })
    }

    pub fn fetch_all(&self) -> Result<Vec<CloudUploadRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, file_name, public_url, key, file_size, uploaded_at,
                        provider_type, expire_days, content_type, delete_url
                 FROM cloud_upload_records
                 ORDER BY uploaded_at DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? {
                records.push(row_to_record(row)?);
            }
            Ok(records)
        })
    }

    pub fn recent(&self, limit: usize) -> Result<Vec<CloudUploadRecord>> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, file_name, public_url, key, file_size, uploaded_at,
                        provider_type, expire_days, content_type, delete_url
                 FROM cloud_upload_records
                 ORDER BY uploaded_at DESC
                 LIMIT ?1",
            )?;
            let mut rows = stmt.query(params![limit_i64])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? {
                records.push(row_to_record(row)?);
            }
            Ok(records)
        })
    }

    pub fn delete_by_id(&self, id: Uuid) -> Result<bool> {
        let id_str = id.to_string();
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "DELETE FROM cloud_upload_records WHERE id = ?1",
                params![id_str],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn delete_by_key(&self, key: &str) -> Result<usize> {
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "DELETE FROM cloud_upload_records WHERE key = ?1",
                params![key],
            )?;
            Ok(changed)
        })
    }

    pub fn clear_all(&self) -> Result<usize> {
        self.db.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM cloud_upload_records", [])?;
            Ok(changed)
        })
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> Result<CloudUploadRecord> {
    let id_str: String = row.get(0)?;
    let id = Uuid::parse_str(&id_str)
        .map_err(|e| DbError::IntegrityCheckFailed(format!("invalid uuid '{id_str}': {e}")))?;
    let file_size_raw: i64 = row.get(4)?;
    let uploaded_at_raw: String = row.get(5)?;
    let provider_raw: String = row.get(6)?;
    let expire_days_raw: Option<i64> = row.get(7)?;

    Ok(CloudUploadRecord {
        id,
        file_name: row.get(1)?,
        public_url: row.get(2)?,
        key: row.get(3)?,
        file_size: u64::try_from(file_size_raw).unwrap_or(0),
        uploaded_at: parse_utc(&uploaded_at_raw)?,
        provider_type: CloudProviderType::from_str(&provider_raw)?,
        expire_days: expire_days_raw.and_then(|v| u32::try_from(v).ok()),
        content_type: row.get(8)?,
        delete_url: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_upload_crud_and_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let db = DatabaseManager::open(&dir.path().join("snapshotty.db")).unwrap();
        let store = CloudUploadHistoryStore::new(db);

        let t1 = Utc::now() - Duration::minutes(10);
        let t2 = Utc::now();

        let r1 = CloudUploadRecord {
            id: Uuid::new_v4(),
            file_name: "shot1.png".into(),
            public_url: "https://cdn.example.com/a/shot1.png".into(),
            key: "snapshotty/shot1.png".into(),
            file_size: 1024,
            uploaded_at: t1,
            provider_type: CloudProviderType::AwsS3,
            expire_days: Some(7),
            content_type: Some("image/png".into()),
            delete_url: None,
        };
        let r2 = CloudUploadRecord {
            id: Uuid::new_v4(),
            file_name: "shot2.png".into(),
            public_url: "https://i.ibb.co/abc/shot2.png".into(),
            key: "abc".into(),
            file_size: 2048,
            uploaded_at: t2,
            provider_type: CloudProviderType::Imgbb,
            expire_days: None,
            content_type: Some("image/png".into()),
            delete_url: Some("https://ibb.co/delete/xyz".into()),
        };

        store.insert(&r1).unwrap();
        store.insert(&r2).unwrap();

        let all = store.fetch_all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], r2);
        assert_eq!(all[1], r1);

        assert!(r1.is_expired(t1 + Duration::days(8)));
        assert!(!r1.is_expired(t1 + Duration::days(3)));
        assert!(!r2.is_expired(t2 + Duration::days(365)));
        assert!(r1.is_image_type());

        assert_eq!(store.delete_by_key("snapshotty/shot1.png").unwrap(), 1);
        assert_eq!(store.fetch_all().unwrap(), vec![r2.clone()]);

        assert!(store.delete_by_id(r2.id).unwrap());
        assert!(store.fetch_all().unwrap().is_empty());

        store.insert(&r1).unwrap();
        assert_eq!(store.clear_all().unwrap(), 1);
        assert!(store.fetch_all().unwrap().is_empty());
    }
}
