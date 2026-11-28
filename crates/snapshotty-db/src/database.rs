use chrono::{DateTime, Local, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

use snapshotty_core::SnapshottyPaths;

pub type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("could not create database directory at {path}: {source}")]
    DirectoryCreationFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not open or migrate database at {path}: {source}")]
    OpenOrMigrationFailed {
        path: PathBuf,
        #[source]
        source: Box<DbError>,
    },

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("database integrity check failed: {0}")]
    IntegrityCheckFailed(String),

    #[error("cannot clear capture cache while a capture or recording is in progress")]
    OperationInProgress,

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("image processing error: {0}")]
    Image(String),

    #[error("unsupported media type for operation: {0}")]
    UnsupportedMedia(String),
}

#[derive(Debug)]
struct DatabaseInner {
    conn: Mutex<Connection>,
    db_path: PathBuf,
}

/// Manages the SQLite database connection (WAL mode) and schema migrations.
#[derive(Debug, Clone)]
pub struct DatabaseManager {
    inner: Arc<DatabaseInner>,
}

impl DatabaseManager {
    /// Opens (or creates) the SQLite database at `db_path`, enables WAL mode,
    /// verifies integrity with `PRAGMA quick_check`, and applies pending migrations.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| DbError::DirectoryCreationFailed {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        match Self::open_and_migrate(db_path) {
            Ok(manager) => Ok(manager),
            Err(err) => Err(DbError::OpenOrMigrationFailed {
                path: db_path.to_path_buf(),
                source: Box::new(err),
            }),
        }
    }

    /// Opens the database at the canonical `SnapshottyPaths::database_path()`.
    pub fn open_default(paths: &SnapshottyPaths) -> Result<Self> {
        Self::open(&paths.database_path())
    }

    fn open_and_migrate(db_path: &Path) -> Result<Self> {
        let mut conn = Connection::open(db_path)?;
        Self::configure_pragmas(&conn)?;
        Self::run_quick_check(&conn)?;
        Self::apply_migrations(&mut conn)?;

        Ok(Self {
            inner: Arc::new(DatabaseInner {
                conn: Mutex::new(conn),
                db_path: db_path.to_path_buf(),
            }),
        })
    }

    fn configure_pragmas(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        Ok(())
    }

    fn run_quick_check(conn: &Connection) -> Result<()> {
        let mut stmt = conn.prepare("PRAGMA quick_check")?;
        let mut rows = stmt.query([])?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            let msg: String = row.get(0)?;
            messages.push(msg);
        }

        if messages.len() == 1 && messages[0].eq_ignore_ascii_case("ok") {
            Ok(())
        } else if messages.is_empty() {
            Err(DbError::IntegrityCheckFailed(
                "PRAGMA quick_check returned no rows".into(),
            ))
        } else {
            Err(DbError::IntegrityCheckFailed(messages.join("; ")))
        }
    }

    fn apply_migrations(conn: &mut Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS _migrations (
                identifier TEXT PRIMARY KEY NOT NULL,
                applied_at TEXT NOT NULL
            );",
        )?;

        let migrations: &[(&str, &str)] = &[
            (
                "v1_create_cloud_upload_records",
                "CREATE TABLE IF NOT EXISTS cloud_upload_records (
                    id TEXT PRIMARY KEY NOT NULL,
                    file_name TEXT NOT NULL,
                    public_url TEXT NOT NULL,
                    key TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    uploaded_at TEXT NOT NULL,
                    provider_type TEXT NOT NULL,
                    expire_days INTEGER,
                    content_type TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_cloud_upload_records_uploaded_at
                    ON cloud_upload_records(uploaded_at);
                CREATE INDEX IF NOT EXISTS idx_cloud_upload_records_key
                    ON cloud_upload_records(key);",
            ),
            (
                "v2_create_capture_history_records",
                "CREATE TABLE IF NOT EXISTS capture_history_records (
                    id TEXT PRIMARY KEY NOT NULL,
                    file_path TEXT NOT NULL,
                    file_name TEXT NOT NULL,
                    capture_type TEXT NOT NULL,
                    width INTEGER,
                    height INTEGER,
                    duration_seconds REAL,
                    file_size INTEGER NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    thumbnail_path TEXT,
                    is_deleted INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS idx_capture_history_type
                    ON capture_history_records(capture_type);
                CREATE INDEX IF NOT EXISTS idx_capture_history_created_at
                    ON capture_history_records(created_at);
                CREATE INDEX IF NOT EXISTS idx_capture_history_file_path
                    ON capture_history_records(file_path);
                CREATE INDEX IF NOT EXISTS idx_capture_history_deleted
                    ON capture_history_records(is_deleted);",
            ),
            (
                "v3_add_cloud_upload_delete_url",
                "ALTER TABLE cloud_upload_records ADD COLUMN delete_url TEXT;",
            ),
        ];

        for &(id, sql) in migrations {
            let already_applied: Option<String> = conn
                .query_row(
                    "SELECT identifier FROM _migrations WHERE identifier = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;

            if already_applied.is_some() {
                continue;
            }

            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO _migrations (identifier, applied_at) VALUES (?1, ?2)",
                [id, &format_utc(Utc::now())],
            )?;
            tx.commit()?;
        }

        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// Runs `PRAGMA quick_check` on the active connection.
    pub fn integrity_check(&self) -> Result<()> {
        self.with_conn(Self::run_quick_check)
    }

    /// Returns the list of applied migration identifiers in application order.
    pub fn applied_migrations(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT identifier FROM _migrations ORDER BY rowid ASC")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            let mut out = Vec::new();
            for item in rows {
                out.push(item?);
            }
            Ok(out)
        })
    }

    pub fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let guard = self
            .inner
            .conn
            .lock()
            .map_err(|_| DbError::IntegrityCheckFailed("database mutex poisoned".into()))?;
        f(&guard)
    }

    pub fn with_conn_mut<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self
            .inner
            .conn
            .lock()
            .map_err(|_| DbError::IntegrityCheckFailed("database mutex poisoned".into()))?;
        f(&mut guard)
    }

    /// Attempts to repair a database by retrying open, truncating WAL, reindexing,
    /// and vacuuming before re-verifying `PRAGMA quick_check` and migrations.
    pub fn attempt_repair(db_path: &Path) -> Result<Self> {
        if let Ok(manager) = Self::open(db_path) {
            return Ok(manager);
        }

        {
            let conn = Connection::open(db_path)?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            conn.execute_batch("REINDEX;")?;
            let _ = conn.execute_batch("VACUUM;");
            Self::run_quick_check(&conn)?;
        }

        Self::open(db_path)
    }

    /// Moves existing `snapshotty.db*` files (including `-wal`, `-shm`, `-journal`) into a
    /// `DatabaseRecovery-<yyyyMMdd-HHmmss>[-N]/` sibling directory and creates a fresh DB.
    pub fn reset_with_recovery_archive(db_path: &Path) -> Result<PathBuf> {
        let timestamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
        Self::reset_with_recovery_archive_with_timestamp(db_path, &timestamp)
    }

    pub(crate) fn reset_with_recovery_archive_with_timestamp(
        db_path: &Path,
        timestamp: &str,
    ) -> Result<PathBuf> {
        let parent = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|source| DbError::DirectoryCreationFailed {
            path: parent.to_path_buf(),
            source,
        })?;

        let base_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| DbError::InvalidPath(db_path.display().to_string()))?;

        let candidate_names = [
            base_name.to_string(),
            format!("{base_name}-wal"),
            format!("{base_name}-shm"),
            format!("{base_name}-journal"),
        ];

        let existing_files: Vec<PathBuf> = candidate_names
            .iter()
            .map(|name| parent.join(name))
            .filter(|p| p.exists())
            .collect();

        let archive_dir = unique_archive_directory(parent, timestamp);
        std::fs::create_dir_all(&archive_dir)?;

        for src in existing_files {
            if let Some(file_name) = src.file_name() {
                let dst = archive_dir.join(file_name);
                move_file(&src, &dst)?;
            }
        }

        let _fresh = Self::open(db_path)?;
        Ok(archive_dir)
    }
}

fn unique_archive_directory(parent: &Path, timestamp: &str) -> PathBuf {
    let base_name = format!("DatabaseRecovery-{timestamp}");
    let mut candidate = parent.join(&base_name);
    let mut suffix = 2usize;
    while candidate.exists() {
        candidate = parent.join(format!("{base_name}-{suffix}"));
        suffix += 1;
    }
    candidate
}

pub(crate) fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dst)?;
            std::fs::remove_file(src)?;
            Ok(())
        }
    }
}

pub(crate) fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub(crate) fn parse_utc(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| DbError::IntegrityCheckFailed(format!("invalid timestamp '{raw}': {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_wal_mode_runs_all_migrations_and_passes_quick_check() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("snapshotty.db");

        let db = DatabaseManager::open(&db_path).unwrap();
        db.integrity_check().unwrap();

        let mode: String = db
            .with_conn(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        let applied = db.applied_migrations().unwrap();
        assert_eq!(
            applied,
            vec![
                "v1_create_cloud_upload_records",
                "v2_create_capture_history_records",
                "v3_add_cloud_upload_delete_url",
            ]
        );

        // Verify v3 added delete_url column
        let has_delete_url: bool = db
            .with_conn(|conn| {
                let mut stmt = conn.prepare("PRAGMA table_info(cloud_upload_records)")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let name: String = row.get(1)?;
                    if name == "delete_url" {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap();
        assert!(has_delete_url);

        // Re-opening existing DB is idempotent
        drop(db);
        let db2 = DatabaseManager::open(&db_path).unwrap();
        assert_eq!(db2.applied_migrations().unwrap().len(), 3);
    }

    #[test]
    fn corrupt_database_fails_open_and_reset_creates_recovery_archive_with_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("snapshotty.db");
        let wal_path = dir.path().join("snapshotty.db-wal");
        let shm_path = dir.path().join("snapshotty.db-shm");

        std::fs::write(&db_path, b"not a valid sqlite database file at all").unwrap();
        assert!(DatabaseManager::open(&db_path).is_err());
        assert!(DatabaseManager::attempt_repair(&db_path).is_err());

        // Simulate active/leftover WAL and SHM sidecar files before reset
        std::fs::write(&wal_path, b"stale wal").unwrap();
        std::fs::write(&shm_path, b"stale shm").unwrap();

        let archive_1 = DatabaseManager::reset_with_recovery_archive_with_timestamp(
            &db_path,
            "20261126-180000",
        )
        .unwrap();
        assert_eq!(
            archive_1.file_name().unwrap().to_str().unwrap(),
            "DatabaseRecovery-20261126-180000"
        );
        assert!(archive_1.join("snapshotty.db").exists());
        assert!(archive_1.join("snapshotty.db-wal").exists());
        assert!(archive_1.join("snapshotty.db-shm").exists());

        // Fresh database is healthy and migrated
        let fresh = DatabaseManager::open(&db_path).unwrap();
        fresh.integrity_check().unwrap();
        assert_eq!(fresh.applied_migrations().unwrap().len(), 3);
        drop(fresh);

        // Second reset at the same timestamp gets -2 suffix
        std::fs::write(&db_path, b"corrupted again").unwrap();
        let archive_2 = DatabaseManager::reset_with_recovery_archive_with_timestamp(
            &db_path,
            "20261126-180000",
        )
        .unwrap();
        assert_eq!(
            archive_2.file_name().unwrap().to_str().unwrap(),
            "DatabaseRecovery-20261126-180000-2"
        );
        assert!(archive_2.join("snapshotty.db").exists());
        DatabaseManager::open(&db_path)
            .unwrap()
            .integrity_check()
            .unwrap();
    }
}
