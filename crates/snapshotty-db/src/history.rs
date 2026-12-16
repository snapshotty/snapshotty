use chrono::{DateTime, Duration, Utc};
use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snapshotty_core::SnapshottyPaths;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

use crate::database::{DatabaseManager, DbError, Result, format_utc, parse_utc};
use crate::recording_metadata::RecordingMetadataStore;

/// Type of capture stored in history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureHistoryType {
    Screenshot,
    Video,
    Gif,
}

impl CaptureHistoryType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }
}

impl fmt::Display for CaptureHistoryType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CaptureHistoryType {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "screenshot" => Ok(Self::Screenshot),
            "video" => Ok(Self::Video),
            "gif" => Ok(Self::Gif),
            other => Err(DbError::IntegrityCheckFailed(format!(
                "unknown capture history type: {other}"
            ))),
        }
    }
}

/// Time window filter for capture history search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryTimeFilter {
    #[default]
    All,
    Last24Hours,
    Last7Days,
    Last30Days,
}

impl HistoryTimeFilter {
    pub fn includes(self, timestamp: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        match self {
            Self::All => true,
            Self::Last24Hours => timestamp >= now - Duration::seconds(86_400),
            Self::Last7Days => timestamp >= now - Duration::seconds(604_800),
            Self::Last30Days => timestamp >= now - Duration::seconds(2_592_000),
        }
    }
}

/// Record of a capture (screenshot, video, or GIF) persisted locally in history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureHistoryRecord {
    pub id: Uuid,
    pub file_path: PathBuf,
    pub file_name: String,
    pub capture_type: CaptureHistoryType,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_seconds: Option<f64>,
    pub file_size: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub thumbnail_path: Option<PathBuf>,
}

impl CaptureHistoryRecord {
    /// Formatted duration string for display (e.g., `"01:30s"`, `"1:01:01s"`).
    pub fn formatted_duration(&self) -> Option<String> {
        let duration = self.duration_seconds?;
        if !duration.is_finite() || duration < 0.0 {
            return None;
        }
        let total_seconds = duration as u64;
        let hours = total_seconds / 3600;
        let mins = (total_seconds % 3600) / 60;
        let secs = total_seconds % 60;
        if hours > 0 {
            Some(format!("{hours}:{mins:02}:{secs:02}s"))
        } else {
            Some(format!("{mins:02}:{secs:02}s"))
        }
    }

    pub fn file_exists(&self) -> bool {
        self.file_path.exists()
    }

    pub fn existing_thumbnail_path(&self) -> Option<&Path> {
        self.thumbnail_path.as_deref().filter(|p| p.exists())
    }
}

/// Persistent SQLite store for capture history records.
#[derive(Debug, Clone)]
pub struct CaptureHistoryStore {
    db: DatabaseManager,
}

impl CaptureHistoryStore {
    pub fn new(db: DatabaseManager) -> Self {
        Self { db }
    }

    pub fn add(&self, record: &CaptureHistoryRecord) -> Result<()> {
        let id = record.id.to_string();
        let file_path = record.file_path.to_string_lossy().into_owned();
        let capture_type = record.capture_type.as_str();
        let width = record.width.map(i64::from);
        let height = record.height.map(i64::from);
        let file_size = i64::try_from(record.file_size).unwrap_or(i64::MAX);
        let created_at = format_utc(record.created_at);
        let updated_at = format_utc(record.updated_at);
        let thumbnail_path = record
            .thumbnail_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());

        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO capture_history_records (
                    id, file_path, file_name, capture_type, width, height,
                    duration_seconds, file_size, created_at, updated_at, thumbnail_path, is_deleted
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
                params![
                    id,
                    file_path,
                    record.file_name,
                    capture_type,
                    width,
                    height,
                    record.duration_seconds,
                    file_size,
                    created_at,
                    updated_at,
                    thumbnail_path,
                ],
            )?;
            Ok(())
        })
    }

    pub fn add_capture(
        &self,
        file_path: &Path,
        capture_type: CaptureHistoryType,
        width: Option<u32>,
        height: Option<u32>,
        duration_seconds: Option<f64>,
    ) -> Result<CaptureHistoryRecord> {
        let file_size = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let now = Utc::now();
        let record = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: file_path.to_path_buf(),
            file_name,
            capture_type,
            width,
            height,
            duration_seconds,
            file_size,
            created_at: now,
            updated_at: now,
            thumbnail_path: None,
        };
        self.add(&record)?;
        Ok(record)
    }

    /// Reads all records newest first.
    pub fn fetch_all(&self) -> Result<Vec<CaptureHistoryRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, file_path, file_name, capture_type, width, height,
                        duration_seconds, file_size, created_at, updated_at, thumbnail_path
                 FROM capture_history_records
                 WHERE is_deleted = 0
                 ORDER BY created_at DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? {
                records.push(row_to_history_record(row)?);
            }
            Ok(records)
        })
    }

    pub fn recent(&self, limit: usize) -> Result<Vec<CaptureHistoryRecord>> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, file_path, file_name, capture_type, width, height,
                        duration_seconds, file_size, created_at, updated_at, thumbnail_path
                 FROM capture_history_records
                 WHERE is_deleted = 0
                 ORDER BY created_at DESC
                 LIMIT ?1",
            )?;
            let mut rows = stmt.query(params![limit_i64])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? {
                records.push(row_to_history_record(row)?);
            }
            Ok(records)
        })
    }

    /// Searches records by case-insensitive filename substring, optional capture type,
    /// and time window relative to `Utc::now()`.
    pub fn search(
        &self,
        query: &str,
        type_filter: Option<CaptureHistoryType>,
        time_filter: HistoryTimeFilter,
    ) -> Result<Vec<CaptureHistoryRecord>> {
        self.search_at(query, type_filter, time_filter, Utc::now())
    }

    pub fn search_at(
        &self,
        query: &str,
        type_filter: Option<CaptureHistoryType>,
        time_filter: HistoryTimeFilter,
        now: DateTime<Utc>,
    ) -> Result<Vec<CaptureHistoryRecord>> {
        let records = self.fetch_all()?;
        let trimmed = query.trim().to_lowercase();
        Ok(records
            .into_iter()
            .filter(|record| {
                let matches_type = type_filter.is_none_or(|wanted| record.capture_type == wanted);
                let matches_time = time_filter.includes(record.created_at, now);
                let matches_query =
                    trimmed.is_empty() || record.file_name.to_lowercase().contains(&trimmed);
                matches_type && matches_time && matches_query
            })
            .collect())
    }

    pub fn update_thumbnail_path(&self, id: Uuid, thumbnail_path: Option<&Path>) -> Result<bool> {
        let id_str = id.to_string();
        let thumb_str = thumbnail_path.map(|p| p.to_string_lossy().into_owned());
        let updated_at = format_utc(Utc::now());
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE capture_history_records
                 SET thumbnail_path = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![thumb_str, updated_at, id_str],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn update_file_path(&self, id: Uuid, new_path: &Path) -> Result<bool> {
        let id_str = id.to_string();
        let new_path_str = new_path.to_string_lossy().into_owned();
        let new_name = new_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let updated_at = format_utc(Utc::now());
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE capture_history_records
                 SET file_path = ?1, file_name = ?2, updated_at = ?3
                 WHERE id = ?4",
                params![new_path_str, new_name, updated_at, id_str],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn update_file_path_by_old_path(&self, old_path: &Path, new_path: &Path) -> Result<usize> {
        let old_path_str = old_path.to_string_lossy().into_owned();
        let new_path_str = new_path.to_string_lossy().into_owned();
        let new_name = new_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let updated_at = format_utc(Utc::now());
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE capture_history_records
                 SET file_path = ?1, file_name = ?2, updated_at = ?3
                 WHERE file_path = ?4",
                params![new_path_str, new_name, updated_at, old_path_str],
            )?;
            Ok(changed)
        })
    }

    /// Marks matching history rows stale after their backing file was overwritten,
    /// refreshing `file_size`/`file_name`, clearing `thumbnail_path`, and evicting thumbnails.
    pub fn mark_file_changed(
        &self,
        file_path: &Path,
        thumbnail_generator: Option<&HistoryThumbnailGenerator>,
    ) -> Result<Vec<Uuid>> {
        let path_str = file_path.to_string_lossy().into_owned();
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let file_size = i64::try_from(std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0))
            .unwrap_or(i64::MAX);
        let updated_at = format_utc(Utc::now());

        let updated_ids = self.db.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let mut ids = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id FROM capture_history_records WHERE file_path = ?1 AND is_deleted = 0",
                )?;
                let mut rows = stmt.query(params![path_str])?;
                while let Some(row) = rows.next()? {
                    let id_str: String = row.get(0)?;
                    let id = Uuid::parse_str(&id_str).map_err(|e| {
                        DbError::IntegrityCheckFailed(format!("invalid uuid '{id_str}': {e}"))
                    })?;
                    ids.push(id);
                }
            }

            if !ids.is_empty() {
                tx.execute(
                    "UPDATE capture_history_records
                     SET file_name = ?1, file_size = ?2, thumbnail_path = NULL, updated_at = ?3
                     WHERE file_path = ?4 AND is_deleted = 0",
                    params![file_name, file_size, updated_at, path_str],
                )?;
            }
            tx.commit()?;
            Ok(ids)
        })?;

        if let Some(generator) = thumbnail_generator {
            for &id in &updated_ids {
                let _ = generator.delete_thumbnail(id);
            }
        }

        Ok(updated_ids)
    }

    pub fn has_record_for_path(&self, file_path: &Path) -> Result<bool> {
        let path_str = file_path.to_string_lossy().into_owned();
        self.db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM capture_history_records WHERE file_path = ?1 AND is_deleted = 0",
                params![path_str],
                |row| row.get(0),
            )?;
            Ok(count > 0)
        })
    }

    pub fn remove_by_id(&self, id: Uuid) -> Result<bool> {
        Ok(self.remove_by_ids(&[id])? > 0)
    }

    pub fn remove_by_ids(&self, ids: &[Uuid]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        let unique: Vec<Uuid> = {
            let mut seen = HashSet::new();
            ids.iter().copied().filter(|id| seen.insert(*id)).collect()
        };

        let (removed, thumb_paths) = self.db.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let mut thumb_paths = Vec::new();
            let mut removed = 0usize;

            for id in &unique {
                let id_str = id.to_string();
                {
                    let mut stmt = tx.prepare(
                        "SELECT thumbnail_path FROM capture_history_records WHERE id = ?1",
                    )?;
                    let mut rows = stmt.query(params![id_str])?;
                    while let Some(row) = rows.next()? {
                        if let Some(path) = row.get::<_, Option<String>>(0)? {
                            thumb_paths.push(PathBuf::from(path));
                        }
                    }
                }

                removed += tx.execute(
                    "DELETE FROM capture_history_records WHERE id = ?1",
                    params![id_str],
                )?;
            }
            tx.commit()?;
            Ok((removed, thumb_paths))
        })?;

        for path in thumb_paths {
            let _ = std::fs::remove_file(path);
        }

        Ok(removed)
    }

    pub fn remove_by_file_path(&self, file_path: &Path) -> Result<usize> {
        let path_str = file_path.to_string_lossy().into_owned();
        let (removed, thumb_paths) = self.db.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let mut thumb_paths = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT thumbnail_path FROM capture_history_records WHERE file_path = ?1",
                )?;
                let mut rows = stmt.query(params![path_str])?;
                while let Some(row) = rows.next()? {
                    if let Some(path) = row.get::<_, Option<String>>(0)? {
                        thumb_paths.push(PathBuf::from(path));
                    }
                }
            }

            let removed = tx.execute(
                "DELETE FROM capture_history_records WHERE file_path = ?1",
                params![path_str],
            )?;
            tx.commit()?;
            Ok((removed, thumb_paths))
        })?;

        for path in thumb_paths {
            let _ = std::fs::remove_file(path);
        }

        Ok(removed)
    }

    /// Removes records older than `days`, unlinking cached thumbnail files. Passing `0` is a no-op.
    pub fn remove_older_than(&self, days: u32, now: DateTime<Utc>) -> Result<usize> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = format_utc(now - Duration::days(i64::from(days)));
        let (changed, thumb_paths) = self.db.with_conn(|conn| {
            let mut thumbs = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT thumbnail_path FROM capture_history_records
                     WHERE created_at < ?1 AND thumbnail_path IS NOT NULL",
                )?;
                let mut rows = stmt.query(params![cutoff])?;
                while let Some(row) = rows.next()? {
                    if let Ok(p) = row.get::<_, String>(0) {
                        thumbs.push(PathBuf::from(p));
                    }
                }
            }
            let changed = conn.execute(
                "DELETE FROM capture_history_records WHERE created_at < ?1",
                params![cutoff],
            )?;
            Ok((changed, thumbs))
        })?;
        for path in thumb_paths {
            let _ = std::fs::remove_file(path);
        }
        Ok(changed)
    }

    /// Trims oldest records if total count exceeds `max_count`, unlinking thumbnails. Passing `0` is a no-op.
    pub fn trim_to_max_count(&self, max_count: usize) -> Result<usize> {
        if max_count == 0 {
            return Ok(0);
        }
        let (deleted, thumb_paths) = self.db.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let total: i64 = tx.query_row(
                "SELECT COUNT(*) FROM capture_history_records WHERE is_deleted = 0",
                [],
                |row| row.get(0),
            )?;
            let total_usize = usize::try_from(total).unwrap_or(0);
            if total_usize <= max_count {
                return Ok((0, Vec::new()));
            }
            let excess = i64::try_from(total_usize - max_count).unwrap_or(i64::MAX);

            let mut ids = Vec::new();
            let mut thumbs = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id, thumbnail_path FROM capture_history_records
                     WHERE is_deleted = 0
                     ORDER BY created_at ASC
                     LIMIT ?1",
                )?;
                let mut rows = stmt.query(params![excess])?;
                while let Some(row) = rows.next()? {
                    let id_str: String = row.get(0)?;
                    ids.push(id_str);
                    if let Ok(Some(p)) = row.get::<_, Option<String>>(1) {
                        thumbs.push(PathBuf::from(p));
                    }
                }
            }

            let mut deleted = 0usize;
            for id_str in ids {
                deleted += tx.execute(
                    "DELETE FROM capture_history_records WHERE id = ?1",
                    params![id_str],
                )?;
            }
            tx.commit()?;
            Ok((deleted, thumbs))
        })?;
        for path in thumb_paths {
            let _ = std::fs::remove_file(path);
        }
        Ok(deleted)
    }

    pub fn clear_all_thumbnail_paths(&self) -> Result<usize> {
        let updated_at = format_utc(Utc::now());
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE capture_history_records
                 SET thumbnail_path = NULL, updated_at = ?1
                 WHERE thumbnail_path IS NOT NULL",
                params![updated_at],
            )?;
            Ok(changed)
        })
    }

    pub fn clear_all(&self) -> Result<usize> {
        let (removed, thumb_paths) = self.db.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let mut thumb_paths = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT thumbnail_path FROM capture_history_records WHERE thumbnail_path IS NOT NULL",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    if let Some(path) = row.get::<_, Option<String>>(0)? {
                        thumb_paths.push(PathBuf::from(path));
                    }
                }
            }
            let removed = tx.execute("DELETE FROM capture_history_records", [])?;
            tx.commit()?;
            Ok((removed, thumb_paths))
        })?;

        for path in thumb_paths {
            let _ = std::fs::remove_file(path);
        }

        Ok(removed)
    }
}

fn row_to_history_record(row: &rusqlite::Row<'_>) -> Result<CaptureHistoryRecord> {
    let id_str: String = row.get(0)?;
    let id = Uuid::parse_str(&id_str)
        .map_err(|e| DbError::IntegrityCheckFailed(format!("invalid uuid '{id_str}': {e}")))?;
    let file_path_str: String = row.get(1)?;
    let capture_type_str: String = row.get(3)?;
    let width_raw: Option<i64> = row.get(4)?;
    let height_raw: Option<i64> = row.get(5)?;
    let duration_seconds: Option<f64> = row.get(6)?;
    let file_size_raw: i64 = row.get(7)?;
    let created_at_str: String = row.get(8)?;
    let updated_at_str: String = row.get(9)?;
    let thumb_raw: Option<String> = row.get(10)?;

    Ok(CaptureHistoryRecord {
        id,
        file_path: PathBuf::from(file_path_str),
        file_name: row.get(2)?,
        capture_type: CaptureHistoryType::from_str(&capture_type_str)?,
        width: width_raw.and_then(|v| u32::try_from(v).ok()),
        height: height_raw.and_then(|v| u32::try_from(v).ok()),
        duration_seconds,
        file_size: u64::try_from(file_size_raw).unwrap_or(0),
        created_at: parse_utc(&created_at_str)?,
        updated_at: parse_utc(&updated_at_str)?,
        thumbnail_path: thumb_raw.map(PathBuf::from),
    })
}

/// Bounded in-memory LRU cache for thumbnails.
#[derive(Debug)]
struct BoundedLruCache {
    capacity: usize,
    entries: HashMap<Uuid, DynamicImage>,
    order: VecDeque<Uuid>,
}

impl BoundedLruCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::with_capacity(capacity.min(256)),
            order: VecDeque::with_capacity(capacity.min(256)),
        }
    }

    fn get(&mut self, key: &Uuid) -> Option<DynamicImage> {
        let value = self.entries.get(key)?.clone();
        self.touch(key);
        Some(value)
    }

    fn insert(&mut self, key: Uuid, value: DynamicImage) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(key) {
            e.insert(value);
            self.touch(&key);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.entries.insert(key, value);
        self.order.push_back(key);
    }

    fn remove(&mut self, key: &Uuid) {
        if self.entries.remove(key).is_some()
            && let Some(pos) = self.order.iter().position(|k| k == key)
        {
            self.order.remove(pos);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn touch(&mut self, key: &Uuid) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(*key);
        }
    }
}

/// Generates and caches max-208px JPEG thumbnails in `HistoryThumbnails/<id>.jpg`
/// with a bounded 160-item in-memory LRU cache.
#[derive(Debug, Clone)]
pub struct HistoryThumbnailGenerator {
    thumbnails_dir: PathBuf,
    cache: Arc<Mutex<BoundedLruCache>>,
}

impl HistoryThumbnailGenerator {
    pub const MAX_DIMENSION: u32 = 208;
    pub const LRU_CAPACITY: usize = 160;
    pub const JPEG_QUALITY: u8 = 58;

    pub fn new(thumbnails_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&thumbnails_dir)?;
        Ok(Self {
            thumbnails_dir,
            cache: Arc::new(Mutex::new(BoundedLruCache::new(Self::LRU_CAPACITY))),
        })
    }

    pub fn from_paths(paths: &SnapshottyPaths) -> Result<Self> {
        Self::new(paths.history_thumbnails_dir())
    }

    pub fn thumbnails_dir(&self) -> &Path {
        &self.thumbnails_dir
    }

    pub fn thumbnail_path_for(&self, id: Uuid) -> PathBuf {
        self.thumbnails_dir.join(format!("{id}.jpg"))
    }

    /// Generates a max-208px JPEG thumbnail for `record` and writes it to
    /// `HistoryThumbnails/<id>.jpg`, populating the LRU cache and updating `store` if given.
    pub fn generate(
        &self,
        record: &CaptureHistoryRecord,
        store: Option<&CaptureHistoryStore>,
    ) -> Result<PathBuf> {
        if !record.file_path.exists() {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("source file missing: {}", record.file_path.display()),
            )));
        }

        match record.capture_type {
            CaptureHistoryType::Screenshot | CaptureHistoryType::Gif => {
                let decoded = image::open(&record.file_path)
                    .map_err(|e| DbError::Image(format!("failed to decode image: {e}")))?;
                self.generate_from_image(record.id, &decoded, store)
            }
            CaptureHistoryType::Video => Err(DbError::UnsupportedMedia(
                "video frame decoding requires a decoded frame via generate_from_image".into(),
            )),
        }
    }

    /// Scales `img` down so neither dimension exceeds `MAX_DIMENSION` (208px) while
    /// preserving aspect ratio, encodes as JPEG, and writes to `HistoryThumbnails/<id>.jpg`.
    pub fn generate_from_image(
        &self,
        id: Uuid,
        img: &DynamicImage,
        store: Option<&CaptureHistoryStore>,
    ) -> Result<PathBuf> {
        let downscaled = downsample_to_max_dimension(img, Self::MAX_DIMENSION);
        let rgb = downscaled.to_rgb8();

        let mut encoded = Vec::new();
        {
            let mut cursor = Cursor::new(&mut encoded);
            let mut encoder = JpegEncoder::new_with_quality(&mut cursor, Self::JPEG_QUALITY);
            encoder
                .encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| DbError::Image(format!("jpeg encode failed: {e}")))?;
        }

        std::fs::create_dir_all(&self.thumbnails_dir)?;
        let out_path = self.thumbnail_path_for(id);
        let tmp_path = self
            .thumbnails_dir
            .join(format!(".{id}.{}.tmp", Uuid::new_v4()));
        std::fs::write(&tmp_path, &encoded)?;
        std::fs::rename(&tmp_path, &out_path)?;

        // Delete any old signature-suffixed cache files for this record ID.
        self.delete_prefixed_files(id, Some(&out_path));

        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(id, downscaled);
        }

        if let Some(store) = store {
            store.update_thumbnail_path(id, Some(&out_path))?;
        }

        Ok(out_path)
    }

    /// Loads the thumbnail from the LRU cache or from `HistoryThumbnails/<id>.jpg` on disk.
    pub fn load_thumbnail(&self, id: Uuid) -> Result<Option<DynamicImage>> {
        if let Ok(mut cache) = self.cache.lock()
            && let Some(img) = cache.get(&id)
        {
            return Ok(Some(img));
        }

        let path = self.thumbnail_path_for(id);
        if !path.exists() {
            return Ok(None);
        }

        let decoded = image::open(&path)
            .map_err(|e| DbError::Image(format!("failed to decode cached thumbnail: {e}")))?;
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(id, decoded.clone());
        }
        Ok(Some(decoded))
    }

    /// Checks only the in-memory LRU cache (without touching disk).
    pub fn get_cached(&self, id: Uuid) -> Option<DynamicImage> {
        self.cache.lock().ok()?.get(&id)
    }

    pub fn cached_len(&self) -> usize {
        self.cache.lock().map(|c| c.len()).unwrap_or(0)
    }

    pub fn delete_thumbnail(&self, id: Uuid) -> Result<()> {
        let path = self.thumbnail_path_for(id);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        self.delete_prefixed_files(id, None);
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(&id);
        }
        Ok(())
    }

    pub fn total_thumbnail_size(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.thumbnails_dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    }

    pub fn clear_all_thumbnails(&self, store: Option<&CaptureHistoryStore>) -> Result<usize> {
        let mut removed = 0usize;
        if self.thumbnails_dir.exists() {
            for entry in std::fs::read_dir(&self.thumbnails_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    std::fs::remove_file(&path)?;
                    removed += 1;
                }
            }
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        if let Some(store) = store {
            store.clear_all_thumbnail_paths()?;
        }
        Ok(removed)
    }

    fn delete_prefixed_files(&self, id: Uuid, keep: Option<&Path>) {
        let prefix = format!("{id}-");
        let Ok(entries) = std::fs::read_dir(&self.thumbnails_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if keep.is_some_and(|k| k == path) {
                continue;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn downsample_to_max_dimension(img: &DynamicImage, max_dim: u32) -> DynamicImage {
    let w = img.width();
    let h = img.height();
    if w <= max_dim && h <= max_dim {
        return img.clone();
    }
    let (new_w, new_h) = if w >= h {
        let scaled_h = ((u64::from(h) * u64::from(max_dim)) / u64::from(w.max(1))) as u32;
        (max_dim, scaled_h.max(1))
    } else {
        let scaled_w = ((u64::from(w) * u64::from(max_dim)) / u64::from(h.max(1))) as u32;
        (scaled_w.max(1), max_dim)
    };
    img.resize_exact(new_w, new_h, FilterType::Triangle)
}

/// Retention policy configuration for capture history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub history_enabled: bool,
    /// Number of days to keep records; `0` means keep forever.
    pub retention_days: u32,
    /// Maximum number of records to retain; `0` means unlimited.
    pub max_count: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            history_enabled: true,
            retention_days: 0,
            max_count: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetentionSweepReport {
    pub deleted_records_by_age: usize,
    pub deleted_records_by_count: usize,
    pub deleted_temp_files: usize,
    pub deleted_thumbnails: usize,
    pub deleted_annotation_sessions: usize,
    pub deleted_video_editor_sessions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedFileSignature {
    pub file_size: u64,
    pub modified_at_milliseconds: i64,
    pub path_extension: String,
}

impl PersistedFileSignature {
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs_f64() * 1000.0).round() as i64)
            .unwrap_or(0);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        Some(Self {
            file_size: meta.len(),
            modified_at_milliseconds: modified_ms,
            path_extension: ext,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionManifestHeader {
    #[serde(alias = "source_file_path")]
    source_file_path: String,
    #[serde(alias = "source_signature")]
    source_signature: PersistedFileSignature,
    #[serde(default, alias = "source_snapshot_file_name")]
    source_snapshot_file_name: Option<String>,
}

/// Enforces retention policies for capture history, temp files, thumbnails,
/// and editor sidecar sessions.
#[derive(Debug, Default, Clone, Copy)]
pub struct CaptureHistoryRetentionService;

impl CaptureHistoryRetentionService {
    /// Collects temp file paths (inside `temp_root`) for records that will be deleted by retention.
    /// `records` must be ordered newest first.
    pub fn temp_file_paths_for_records_to_delete(
        records: &[CaptureHistoryRecord],
        retention_days: u32,
        max_count: usize,
        now: DateTime<Utc>,
        temp_root: &Path,
    ) -> Vec<PathBuf> {
        let mut paths_to_delete = Vec::new();
        let mut seen = HashSet::new();

        if retention_days > 0 {
            let cutoff = now - Duration::days(i64::from(retention_days));
            for record in records {
                if record.created_at < cutoff
                    && is_path_inside_temp_captures(&record.file_path, temp_root)
                    && seen.insert(record.file_path.clone())
                {
                    paths_to_delete.push(record.file_path.clone());
                }
            }
        }

        if max_count > 0 && records.len() > max_count {
            let excess = records.len() - max_count;
            for record in &records[records.len() - excess..] {
                if is_path_inside_temp_captures(&record.file_path, temp_root)
                    && seen.insert(record.file_path.clone())
                {
                    paths_to_delete.push(record.file_path.clone());
                }
            }
        }

        paths_to_delete
    }

    /// Performs a single retention sweep. Orphan thumbnail and sidecar cleanup ONLY
    /// proceeds when database fetches succeed, preventing accidental data loss if the DB fails.
    pub fn sweep(
        &self,
        store: &CaptureHistoryStore,
        paths: &SnapshottyPaths,
        policy: &RetentionPolicy,
        now: DateTime<Utc>,
    ) -> Result<RetentionSweepReport> {
        if !policy.history_enabled {
            return Ok(RetentionSweepReport::default());
        }
        let mut report = self.sweep_records(store, paths, policy, now)?;
        let remaining_records = store.fetch_all()?;
        report.deleted_annotation_sessions = Self::cleanup_orphaned_annotation_sessions(
            &remaining_records,
            &paths.annotation_sessions_dir(),
        );
        report.deleted_video_editor_sessions = Self::cleanup_orphaned_video_editor_sessions(
            &remaining_records,
            &paths.video_editor_sessions_dir(),
        );
        Ok(report)
    }

    /// Age / count retention of history records, the temporary captures they point to, and orphaned
    /// thumbnails. Unlike [`Self::sweep`] it never touches editor sessions: those keep the untouched
    /// original of files edited in place, including files that were never in the history.
    pub fn sweep_records(
        &self,
        store: &CaptureHistoryStore,
        paths: &SnapshottyPaths,
        policy: &RetentionPolicy,
        now: DateTime<Utc>,
    ) -> Result<RetentionSweepReport> {
        if !policy.history_enabled {
            return Ok(RetentionSweepReport::default());
        }

        let records_before = store.fetch_all()?;
        let temp_candidates = Self::temp_file_paths_for_records_to_delete(
            &records_before,
            policy.retention_days,
            policy.max_count,
            now,
            &paths.captures_dir(),
        );

        let deleted_records_by_age = if policy.retention_days > 0 {
            store.remove_older_than(policy.retention_days, now)?
        } else {
            0
        };

        let deleted_records_by_count = if policy.max_count > 0 {
            store.trim_to_max_count(policy.max_count)?
        } else {
            0
        };

        let mut deleted_temp_files = 0usize;
        for temp_path in &temp_candidates {
            if !store.has_record_for_path(temp_path)?
                && temp_path.exists()
                && std::fs::remove_file(temp_path).is_ok()
            {
                let _ = RecordingMetadataStore::delete(temp_path, paths);
                deleted_temp_files += 1;
            }
        }

        // Only perform orphan cleanup if post-retention DB read succeeds.
        let remaining_records = store.fetch_all()?;
        let deleted_thumbnails =
            Self::cleanup_orphaned_thumbnails(&remaining_records, &paths.history_thumbnails_dir());

        Ok(RetentionSweepReport {
            deleted_records_by_age,
            deleted_records_by_count,
            deleted_temp_files,
            deleted_thumbnails,
            ..RetentionSweepReport::default()
        })
    }

    /// Deletes all history records, thumbnails, and editor session sidecars while leaving
    /// original capture files untouched.
    pub fn clear_all_history(
        &self,
        store: &CaptureHistoryStore,
        thumbnails: &HistoryThumbnailGenerator,
        paths: &SnapshottyPaths,
    ) -> Result<()> {
        store.clear_all()?;
        thumbnails.clear_all_thumbnails(Some(store))?;
        let ann_dir = paths.annotation_sessions_dir();
        if ann_dir.exists() {
            let _ = std::fs::remove_dir_all(&ann_dir);
        }
        let vid_dir = paths.video_editor_sessions_dir();
        if vid_dir.exists() {
            let _ = std::fs::remove_dir_all(&vid_dir);
        }
        Ok(())
    }

    /// Thumbnails are named `<UUID>` or `<UUID>-<cache signature>`.
    pub fn thumbnail_belongs_to_any(stem: &str, record_ids: &HashSet<String>) -> bool {
        const UUID_LEN: usize = 36;
        if stem.len() < UUID_LEN {
            return false;
        }
        let Some((prefix, rest)) = stem.split_at_checked(UUID_LEN) else {
            return false;
        };
        record_ids.contains(prefix) && (rest.is_empty() || rest.starts_with('-'))
    }

    fn cleanup_orphaned_thumbnails(records: &[CaptureHistoryRecord], thumbs_dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(thumbs_dir) else {
            return 0;
        };
        let active_ids: HashSet<String> = records.iter().map(|r| r.id.to_string()).collect();
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !Self::thumbnail_belongs_to_any(stem, &active_ids)
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
        removed
    }

    fn cleanup_orphaned_annotation_sessions(
        records: &[CaptureHistoryRecord],
        sessions_dir: &Path,
    ) -> usize {
        let active_paths: HashSet<String> = records
            .iter()
            .filter(|r| r.capture_type == CaptureHistoryType::Screenshot)
            .map(|r| normalize_path_string(&r.file_path))
            .collect();
        Self::cleanup_session_directory(sessions_dir, &active_paths, false)
    }

    fn cleanup_orphaned_video_editor_sessions(
        records: &[CaptureHistoryRecord],
        sessions_dir: &Path,
    ) -> usize {
        let active_paths: HashSet<String> = records
            .iter()
            .map(|r| normalize_path_string(&r.file_path))
            .collect();
        Self::cleanup_session_directory(sessions_dir, &active_paths, true)
    }

    fn cleanup_session_directory(
        sessions_dir: &Path,
        active_paths: &HashSet<String>,
        require_snapshot: bool,
    ) -> usize {
        let Ok(entries) = std::fs::read_dir(sessions_dir) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let manifest_path = dir.join("manifest.json");
            let keep = std::fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|s| serde_json::from_str::<SessionManifestHeader>(&s).ok())
                .is_some_and(|manifest| {
                    let norm = normalize_path_string(Path::new(&manifest.source_file_path));
                    let source = Path::new(&manifest.source_file_path);
                    let sig_ok = active_paths.contains(&norm)
                        && source.exists()
                        && PersistedFileSignature::from_path(source)
                            .is_some_and(|sig| sig == manifest.source_signature);
                    if !sig_ok {
                        return false;
                    }
                    if require_snapshot {
                        manifest
                            .source_snapshot_file_name
                            .as_deref()
                            .is_some_and(|name| !name.is_empty() && dir.join(name).exists())
                    } else {
                        true
                    }
                });

            if !keep && std::fs::remove_dir_all(&dir).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn normalize_path_string(path: &Path) -> String {
    normalize_path(path).to_string_lossy().into_owned()
}

pub(crate) fn path_hash(normalized_path: &str) -> String {
    let digest = Sha256::digest(normalized_path.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn is_path_inside_temp_captures(path: &Path, temp_root: &Path) -> bool {
    let norm_root = normalize_path(temp_root);
    let norm_path = normalize_path(path);
    if !norm_path.starts_with(&norm_root) || norm_path == norm_root {
        return false;
    }
    let Ok(rel) = norm_path.strip_prefix(&norm_root) else {
        return false;
    };
    let Some(first_comp) = rel.components().next() else {
        return false;
    };
    !matches!(
        first_comp.as_os_str().to_str(),
        Some(
            "RecordingProcessing"
                | "RecordingMetadata"
                | "AutomationRuns"
                | "AnnotateDrag"
                | "PinDrags"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn test_paths(root: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(root.join("config"), root.join("data"), root.join("state"))
    }

    /// The history panel used to look only at the newest 240 captures, so an older capture could
    /// not be found by name. Search covers every record.
    #[test]
    fn search_finds_captures_older_than_the_newest_few_hundred() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store =
            CaptureHistoryStore::new(DatabaseManager::open(&paths.database_path()).unwrap());
        let now = Utc::now();
        for i in 0..400 {
            let name = if i == 0 {
                "needle_old.png".to_string()
            } else {
                format!("shot_{i}.png")
            };
            let stamp = now - Duration::minutes(i64::from(400 - i));
            store
                .add(&CaptureHistoryRecord {
                    id: Uuid::new_v4(),
                    file_path: dir.path().join(&name),
                    file_name: name,
                    capture_type: CaptureHistoryType::Screenshot,
                    width: None,
                    height: None,
                    duration_seconds: None,
                    file_size: 1,
                    created_at: stamp,
                    updated_at: stamp,
                    thumbnail_path: None,
                })
                .unwrap();
        }
        assert_eq!(
            store
                .recent(240)
                .unwrap()
                .iter()
                .filter(|r| r.file_name == "needle_old.png")
                .count(),
            0
        );
        let found = store
            .search("NEEDLE", None, HistoryTimeFilter::All)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_name, "needle_old.png");
    }

    #[test]
    fn history_search_type_and_time_filters_and_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let db = DatabaseManager::open(&paths.database_path()).unwrap();
        let store = CaptureHistoryStore::new(db);
        let thumbs = HistoryThumbnailGenerator::from_paths(&paths).unwrap();

        let img_path = dir.path().join("alpha_shot.png");
        let img =
            DynamicImage::ImageRgba8(ImageBuffer::from_pixel(400, 300, Rgba([255, 0, 0, 255])));
        img.save(&img_path).unwrap();

        let now = Utc::now();
        let r1 = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: img_path.clone(),
            file_name: "alpha_shot.png".into(),
            capture_type: CaptureHistoryType::Screenshot,
            width: Some(400),
            height: Some(300),
            duration_seconds: None,
            file_size: 100,
            created_at: now - Duration::hours(2),
            updated_at: now - Duration::hours(2),
            thumbnail_path: None,
        };
        let r2 = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: dir.path().join("beta_demo.mp4"),
            file_name: "beta_demo.mp4".into(),
            capture_type: CaptureHistoryType::Video,
            width: Some(1920),
            height: Some(1080),
            duration_seconds: Some(90.0),
            file_size: 2048,
            created_at: now - Duration::days(10),
            updated_at: now - Duration::days(10),
            thumbnail_path: None,
        };
        store.add(&r1).unwrap();
        store.add(&r2).unwrap();

        assert_eq!(r2.formatted_duration().as_deref(), Some("01:30s"));

        // Search by query + type + time
        let found = store
            .search_at(
                "ALPHA",
                Some(CaptureHistoryType::Screenshot),
                HistoryTimeFilter::Last24Hours,
                now,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, r1.id);

        let last_30d_videos = store
            .search_at(
                "",
                Some(CaptureHistoryType::Video),
                HistoryTimeFilter::Last30Days,
                now,
            )
            .unwrap();
        assert_eq!(last_30d_videos.len(), 1);
        assert_eq!(last_30d_videos[0].id, r2.id);

        // Generate thumbnail + mark file changed
        let thumb_path = thumbs.generate(&r1, Some(&store)).unwrap();
        assert!(thumb_path.exists());
        assert_eq!(
            thumb_path.file_name().unwrap().to_str().unwrap(),
            format!("{}.jpg", r1.id)
        );

        std::fs::write(&img_path, b"updated image payload bytes").unwrap();
        let changed = store.mark_file_changed(&img_path, Some(&thumbs)).unwrap();
        assert_eq!(changed, vec![r1.id]);
        assert!(!thumb_path.exists());
        let refreshed = store.fetch_all().unwrap();
        let updated_r1 = refreshed.iter().find(|r| r.id == r1.id).unwrap();
        assert!(updated_r1.thumbnail_path.is_none());
        assert_eq!(updated_r1.file_size, 27);
    }

    #[test]
    fn thumbnail_generator_downscales_to_208_and_enforces_lru_160() {
        let dir = tempfile::tempdir().unwrap();
        let generator =
            HistoryThumbnailGenerator::new(dir.path().join("HistoryThumbnails")).unwrap();

        let big =
            DynamicImage::ImageRgba8(ImageBuffer::from_pixel(832, 416, Rgba([0, 128, 255, 255])));
        let first_id = Uuid::new_v4();
        let path = generator.generate_from_image(first_id, &big, None).unwrap();
        assert!(path.exists());
        let loaded = image::open(&path).unwrap();
        assert_eq!(loaded.width(), 208);
        assert_eq!(loaded.height(), 104);

        // Fill cache beyond 160 items and verify bounded size & eviction of oldest
        let small =
            DynamicImage::ImageRgba8(ImageBuffer::from_pixel(32, 32, Rgba([10, 20, 30, 255])));
        for _ in 0..165 {
            let id = Uuid::new_v4();
            generator.generate_from_image(id, &small, None).unwrap();
        }
        assert_eq!(
            generator.cached_len(),
            HistoryThumbnailGenerator::LRU_CAPACITY
        );
        assert!(generator.get_cached(first_id).is_none());
        // Disk file is still loadable on demand
        assert!(generator.load_thumbnail(first_id).unwrap().is_some());
    }

    #[test]
    fn retention_sweep_deletes_age_overflow_temp_and_orphan_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.captures_dir()).unwrap();
        std::fs::create_dir_all(paths.history_thumbnails_dir()).unwrap();
        std::fs::create_dir_all(paths.annotation_sessions_dir()).unwrap();
        std::fs::create_dir_all(paths.video_editor_sessions_dir()).unwrap();

        let db = DatabaseManager::open(&paths.database_path()).unwrap();
        let store = CaptureHistoryStore::new(db);
        let now = Utc::now();

        let keep_file = paths.captures_dir().join("keep.png");
        let overflow_file = paths.captures_dir().join("overflow.png");
        let old_file = paths.captures_dir().join("old.png");
        std::fs::write(&keep_file, b"keep").unwrap();
        std::fs::write(&overflow_file, b"overflow").unwrap();
        std::fs::write(&old_file, b"old").unwrap();

        let keep_rec = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: keep_file.clone(),
            file_name: "keep.png".into(),
            capture_type: CaptureHistoryType::Screenshot,
            width: None,
            height: None,
            duration_seconds: None,
            file_size: 4,
            created_at: now - Duration::hours(1),
            updated_at: now - Duration::hours(1),
            thumbnail_path: None,
        };
        let overflow_rec = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: overflow_file.clone(),
            file_name: "overflow.png".into(),
            capture_type: CaptureHistoryType::Screenshot,
            width: None,
            height: None,
            duration_seconds: None,
            file_size: 8,
            created_at: now - Duration::days(2),
            updated_at: now - Duration::days(2),
            thumbnail_path: None,
        };
        let old_rec = CaptureHistoryRecord {
            id: Uuid::new_v4(),
            file_path: old_file.clone(),
            file_name: "old.png".into(),
            capture_type: CaptureHistoryType::Screenshot,
            width: None,
            height: None,
            duration_seconds: None,
            file_size: 3,
            created_at: now - Duration::days(40),
            updated_at: now - Duration::days(40),
            thumbnail_path: None,
        };
        store.add(&keep_rec).unwrap();
        store.add(&overflow_rec).unwrap();
        store.add(&old_rec).unwrap();

        // Thumbnails: one active, one orphan
        let keep_thumb = paths
            .history_thumbnails_dir()
            .join(format!("{}.jpg", keep_rec.id));
        let orphan_thumb = paths
            .history_thumbnails_dir()
            .join(format!("{}.jpg", Uuid::new_v4()));
        std::fs::write(&keep_thumb, b"t1").unwrap();
        std::fs::write(&orphan_thumb, b"t2").unwrap();

        // Annotation sessions: one valid for keep_file, one orphan
        let keep_hash = path_hash(&normalize_path_string(&keep_file));
        let keep_ann_dir = paths.annotation_sessions_dir().join(&keep_hash);
        std::fs::create_dir_all(&keep_ann_dir).unwrap();
        let keep_sig = PersistedFileSignature::from_path(&keep_file).unwrap();
        std::fs::write(
            keep_ann_dir.join("manifest.json"),
            serde_json::json!({
                "sourceFilePath": normalize_path_string(&keep_file),
                "sourceSignature": keep_sig,
            })
            .to_string(),
        )
        .unwrap();

        let orphan_ann_dir = paths.annotation_sessions_dir().join("deadbeef");
        std::fs::create_dir_all(&orphan_ann_dir).unwrap();
        std::fs::write(
            orphan_ann_dir.join("manifest.json"),
            serde_json::json!({
                "sourceFilePath": "/nonexistent/file.png",
                "sourceSignature": keep_sig,
            })
            .to_string(),
        )
        .unwrap();

        // Video editor session orphan (no snapshot or missing source)
        let orphan_vid_dir = paths.video_editor_sessions_dir().join("cafebabe");
        std::fs::create_dir_all(&orphan_vid_dir).unwrap();
        std::fs::write(orphan_vid_dir.join("manifest.json"), "{}").unwrap();

        let report = CaptureHistoryRetentionService
            .sweep(
                &store,
                &paths,
                &RetentionPolicy {
                    history_enabled: true,
                    retention_days: 30,
                    max_count: 1,
                },
                now,
            )
            .unwrap();

        assert_eq!(report.deleted_records_by_age, 1);
        assert_eq!(report.deleted_records_by_count, 1);
        assert_eq!(report.deleted_temp_files, 2);
        assert_eq!(report.deleted_thumbnails, 1);
        assert_eq!(report.deleted_annotation_sessions, 1);
        assert_eq!(report.deleted_video_editor_sessions, 1);

        assert!(keep_file.exists());
        assert!(!overflow_file.exists());
        assert!(!old_file.exists());
        assert!(keep_thumb.exists());
        assert!(!orphan_thumb.exists());
        assert!(keep_ann_dir.exists());
        assert!(!orphan_ann_dir.exists());
        assert!(!orphan_vid_dir.exists());
    }

    #[test]
    fn records_sweep_trims_history_but_never_deletes_editor_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.captures_dir()).unwrap();
        std::fs::create_dir_all(paths.history_thumbnails_dir()).unwrap();
        std::fs::create_dir_all(paths.video_editor_sessions_dir()).unwrap();
        let db = DatabaseManager::open(&paths.database_path()).unwrap();
        let store = CaptureHistoryStore::new(db);
        let now = Utc::now();

        // An old temporary capture and a recent one.
        let old_file = paths.captures_dir().join("old.png");
        let new_file = paths.captures_dir().join("new.png");
        std::fs::write(&old_file, b"old").unwrap();
        std::fs::write(&new_file, b"new").unwrap();
        for (file, name, age) in [(&old_file, "old.png", 40), (&new_file, "new.png", 1)] {
            store
                .add(&CaptureHistoryRecord {
                    id: Uuid::new_v4(),
                    file_path: file.clone(),
                    file_name: name.into(),
                    capture_type: CaptureHistoryType::Screenshot,
                    width: None,
                    height: None,
                    duration_seconds: None,
                    file_size: 3,
                    created_at: now - Duration::days(age),
                    updated_at: now - Duration::days(age),
                    thumbnail_path: None,
                })
                .unwrap();
        }

        // The preserved original of a video edited in place that was never in the history. The full
        // sweep treats it as an orphan; the records sweep must not touch it.
        let session = paths.video_editor_sessions_dir().join("master");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("manifest.json"), "{}").unwrap();
        std::fs::write(session.join("source.mp4"), b"the only copy of the original").unwrap();

        let policy = RetentionPolicy {
            history_enabled: true,
            retention_days: 30,
            max_count: 0,
        };
        let report = CaptureHistoryRetentionService
            .sweep_records(&store, &paths, &policy, now)
            .unwrap();
        assert_eq!(report.deleted_records_by_age, 1);
        assert_eq!(report.deleted_temp_files, 1);
        assert!(!old_file.exists() && new_file.exists());
        assert_eq!(report.deleted_video_editor_sessions, 0);
        assert!(
            session.join("source.mp4").exists(),
            "records retention must never delete an editor session"
        );

        // Disabled history means nothing is swept at all.
        let disabled = RetentionPolicy {
            history_enabled: false,
            ..policy
        };
        let none = CaptureHistoryRetentionService
            .sweep_records(&store, &paths, &disabled, now)
            .unwrap();
        assert_eq!(none.deleted_records_by_age, 0);
        assert!(new_file.exists());
    }

    #[test]
    fn retention_sweep_preserves_sidecars_when_db_fetch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.history_thumbnails_dir()).unwrap();
        std::fs::create_dir_all(paths.annotation_sessions_dir()).unwrap();

        let db = DatabaseManager::open(&paths.database_path()).unwrap();
        let store = CaptureHistoryStore::new(db.clone());

        let thumb = paths
            .history_thumbnails_dir()
            .join(format!("{}.jpg", Uuid::new_v4()));
        std::fs::write(&thumb, b"thumb").unwrap();
        let session_dir = paths.annotation_sessions_dir().join("somehash");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("manifest.json"), "{}").unwrap();

        // Simulate DB read failure by dropping the table
        db.with_conn(|conn| {
            conn.execute_batch("DROP TABLE capture_history_records;")?;
            Ok(())
        })
        .unwrap();

        let res = CaptureHistoryRetentionService.sweep(
            &store,
            &paths,
            &RetentionPolicy {
                history_enabled: true,
                retention_days: 7,
                max_count: 10,
            },
            Utc::now(),
        );
        assert!(res.is_err());
        assert!(thumb.exists());
        assert!(session_dir.exists());
    }
}
