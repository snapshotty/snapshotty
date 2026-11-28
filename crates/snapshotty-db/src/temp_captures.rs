use chrono::{DateTime, Duration, Utc};
use snapshotty_core::{CaptureKind, CaptureOutputNaming, SnapshottyPaths};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::database::{DbError, Result, format_utc, move_file};
use crate::history::{
    CaptureHistoryStore, PersistedFileSignature, is_path_inside_temp_captures, normalize_path,
    normalize_path_string, path_hash,
};
use crate::recording_metadata::RecordingMetadataStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingSavePlan {
    pub final_directory: PathBuf,
    pub processing_directory: PathBuf,
    pub auto_save_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrphanCleanupPolicy {
    pub history_enabled: bool,
    /// Number of days to preserve unreferenced temp captures when history is enabled; `0` preserves indefinitely.
    pub retention_days: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrphanCleanupReport {
    pub deleted_count: usize,
    pub preserved_history_count: usize,
    pub preserved_clipboard_count: usize,
    pub preserved_retention_window_count: usize,
}

/// Manages lifecycle of temporary capture files when auto-save is disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct TempCaptureManager;

impl TempCaptureManager {
    /// Resolves the destination directory for a capture based on `save_enabled`.
    /// Returns `export_dir` when `save_enabled` is true, or `paths.captures_dir()` when false.
    pub fn resolve_save_directory(
        _kind: CaptureKind,
        save_enabled: bool,
        export_dir: &Path,
        paths: &SnapshottyPaths,
    ) -> PathBuf {
        if save_enabled {
            export_dir.to_path_buf()
        } else {
            let temp_dir = paths.captures_dir();
            let _ = std::fs::create_dir_all(&temp_dir);
            temp_dir
        }
    }

    /// Resolves final and per-session `RecordingProcessing/<uuid>/` directories for recording output.
    pub fn make_recording_save_plan(
        save_enabled: bool,
        export_dir: &Path,
        paths: &SnapshottyPaths,
    ) -> Result<RecordingSavePlan> {
        let final_directory =
            Self::resolve_save_directory(CaptureKind::Recording, save_enabled, export_dir, paths);
        let processing_root = paths.recording_processing_dir();
        std::fs::create_dir_all(&processing_root)?;
        let processing_directory = processing_root.join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&processing_directory)?;

        Ok(RecordingSavePlan {
            final_directory,
            processing_directory,
            auto_save_enabled: save_enabled,
        })
    }

    /// Builds a unique fallback path inside the temp captures directory if final export move fails.
    pub fn make_recovered_recording_path(source_path: &Path, paths: &SnapshottyPaths) -> PathBuf {
        let temp_dir = paths.captures_dir();
        let _ = std::fs::create_dir_all(&temp_dir);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("mov");
        let stem = source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Recording");
        CaptureOutputNaming::make_unique_file_path(&temp_dir, Path::new(stem), ext)
    }

    /// Deletes a `RecordingProcessing/<uuid>/` directory if it is strictly inside `paths.recording_processing_dir()`.
    pub fn delete_recording_processing_directory(
        directory: &Path,
        paths: &SnapshottyPaths,
    ) -> Result<()> {
        let root = normalize_path(&paths.recording_processing_dir());
        let target = normalize_path(directory);
        if !target.starts_with(&root) || target == root {
            return Err(DbError::InvalidPath(format!(
                "path outside recording processing root: {}",
                directory.display()
            )));
        }
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        Ok(())
    }

    /// Returns true if `path` resides inside `paths.captures_dir()` (excluding internal metadata/processing subdirectories).
    pub fn is_temp_file(path: &Path, paths: &SnapshottyPaths) -> bool {
        is_path_inside_temp_captures(path, &paths.captures_dir())
    }

    /// Moves a temporary capture file to `export_dir`, preserving any relative naming-template
    /// subdirectories, migrating recording metadata and editor session sidecars, and pruning empty
    /// temp subdirectories.
    pub fn save_to_export_location(
        temp_path: &Path,
        export_dir: &Path,
        paths: &SnapshottyPaths,
    ) -> Result<PathBuf> {
        if !Self::is_temp_file(temp_path, paths) {
            return Err(DbError::InvalidPath(format!(
                "source is not a temp capture file: {}",
                temp_path.display()
            )));
        }
        if !temp_path.exists() {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("temp file missing: {}", temp_path.display()),
            )));
        }

        let temp_root = normalize_path(&paths.captures_dir());
        let norm_temp = normalize_path(temp_path);
        let relative_path = norm_temp.strip_prefix(&temp_root).map_err(|_| {
            DbError::InvalidPath(format!(
                "could not resolve relative temp path for {}",
                temp_path.display()
            ))
        })?;
        if relative_path.as_os_str().is_empty() {
            return Err(DbError::InvalidPath(
                "relative temp path cannot be empty".into(),
            ));
        }

        let destination = export_dir.join(relative_path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }

        move_file(temp_path, &destination)?;

        // Migrate recording metadata and editor session sidecars to follow the moved file.
        let _ = RecordingMetadataStore::move_association(temp_path, &destination, paths);
        move_editor_sidecar(&paths.annotation_sessions_dir(), temp_path, &destination);
        move_editor_sidecar(&paths.video_editor_sessions_dir(), temp_path, &destination);

        if let Some(parent) = temp_path.parent() {
            prune_empty_temp_directories(parent, &paths.captures_dir());
        }

        Ok(destination)
    }

    /// Deletes a temp capture file, its recording metadata (if any), and prunes empty parent subdirs.
    pub fn delete_temp_file(path: &Path, paths: &SnapshottyPaths) -> Result<()> {
        if !Self::is_temp_file(path, paths) {
            return Err(DbError::InvalidPath(format!(
                "not a temp capture file: {}",
                path.display()
            )));
        }
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        let _ = RecordingMetadataStore::delete(path, paths);
        if let Some(parent) = path.parent() {
            prune_empty_temp_directories(parent, &paths.captures_dir());
        }
        Ok(())
    }

    /// Cleans up orphaned temp capture files while preserving files referenced in
    /// capture history, files referenced on the active clipboard, or files within
    /// the active history retention window.
    pub fn cleanup_orphaned_files(
        paths: &SnapshottyPaths,
        history_store: Option<&CaptureHistoryStore>,
        active_clipboard_paths: &[PathBuf],
        policy: &OrphanCleanupPolicy,
        now: DateTime<Utc>,
    ) -> Result<OrphanCleanupReport> {
        let temp_root = paths.captures_dir();
        if !temp_root.exists() {
            return Ok(OrphanCleanupReport::default());
        }

        let clipboard_set: HashSet<String> = active_clipboard_paths
            .iter()
            .map(|p| normalize_path_string(p))
            .collect();

        let mut files = Vec::new();
        collect_temp_files(&temp_root, &temp_root, &mut files)?;

        let mut report = OrphanCleanupReport::default();
        let mut dirs_to_prune = Vec::new();

        for file_path in files {
            let norm_str = normalize_path_string(&file_path);
            if clipboard_set.contains(&norm_str) {
                report.preserved_clipboard_count += 1;
                continue;
            }

            if let Some(store) = history_store {
                match store.has_record_for_path(&file_path) {
                    Ok(true) => {
                        report.preserved_history_count += 1;
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) if policy.history_enabled => {
                        report.preserved_retention_window_count += 1;
                        continue;
                    }
                    Err(_) => {}
                }
            } else if policy.history_enabled {
                report.preserved_retention_window_count += 1;
                continue;
            }

            if should_preserve_for_history_retention(&file_path, policy, now) {
                report.preserved_retention_window_count += 1;
                continue;
            }

            if std::fs::remove_file(&file_path).is_ok() {
                let _ = RecordingMetadataStore::delete(&file_path, paths);
                if let Some(parent) = file_path.parent() {
                    dirs_to_prune.push(parent.to_path_buf());
                }
                report.deleted_count += 1;
            }
        }

        for dir in dirs_to_prune {
            prune_empty_temp_directories(&dir, &temp_root);
        }

        Ok(report)
    }
}

/// Manages temporary capture storage size calculation and safe cache clearing.
#[derive(Debug, Default, Clone, Copy)]
pub struct CaptureStorageManager;

impl CaptureStorageManager {
    /// Calculates the total byte size of all regular non-hidden files under `paths.captures_dir()`.
    pub fn calculate_cache_size(paths: &SnapshottyPaths) -> Result<u64> {
        let root = paths.captures_dir();
        if !root.exists() {
            return Ok(0);
        }
        let mut total = 0u64;
        sum_directory_bytes(&root, &mut total)?;
        Ok(total)
    }

    /// Recursively removes cached capture files inside `paths.captures_dir()` while preserving
    /// internal metadata/processing/automation directories. Refuses with `DbError::OperationInProgress`
    /// if a capture or recording is active.
    pub fn clear_cache(
        paths: &SnapshottyPaths,
        history_store: Option<&CaptureHistoryStore>,
        operation_in_progress: bool,
    ) -> Result<usize> {
        if operation_in_progress {
            return Err(DbError::OperationInProgress);
        }

        let root = paths.captures_dir();
        if !root.exists() {
            return Ok(0);
        }

        let mut deleted_paths = Vec::new();
        clear_cache_dir_recursive(&root, &root, &mut deleted_paths)?;

        for path in &deleted_paths {
            if let Some(store) = history_store {
                let _ = store.remove_by_file_path(path);
            }
            let _ = RecordingMetadataStore::delete(path, paths);
        }

        Ok(deleted_paths.len())
    }
}

fn clear_cache_dir_recursive(
    root: &Path,
    dir: &Path,
    deleted_paths: &mut Vec<PathBuf>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if dir == root
            && matches!(
                name_str.as_ref(),
                "RecordingProcessing" | "RecordingMetadata" | "AutomationRuns"
            )
        {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            clear_cache_dir_recursive(root, &path, deleted_paths)?;
            let _ = std::fs::remove_dir(&path);
        } else if std::fs::remove_file(&path).is_ok() {
            deleted_paths.push(path);
        }
    }
    Ok(())
}

fn sum_directory_bytes(dir: &Path, total: &mut u64) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            sum_directory_bytes(&path, total)?;
        } else if meta.is_file() {
            *total = total.saturating_add(meta.len());
        }
    }
    Ok(())
}

fn collect_temp_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if dir == root
            && matches!(
                name_str.as_ref(),
                "RecordingProcessing"
                    | "RecordingMetadata"
                    | "AutomationRuns"
                    | "AnnotateDrag"
                    | "PinDrags"
            )
        {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            collect_temp_files(root, &path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn prune_empty_temp_directories(start_dir: &Path, temp_root: &Path) {
    let norm_root = normalize_path(temp_root);
    let mut current = normalize_path(start_dir);
    while current.starts_with(&norm_root) && current != norm_root {
        let Ok(mut entries) = std::fs::read_dir(&current) else {
            break;
        };
        if entries.next().is_some() {
            break;
        }
        if std::fs::remove_dir(&current).is_err() {
            break;
        }
        if !current.pop() {
            break;
        }
    }
}

fn should_preserve_for_history_retention(
    file_path: &Path,
    policy: &OrphanCleanupPolicy,
    now: DateTime<Utc>,
) -> bool {
    if !policy.history_enabled {
        return false;
    }
    if policy.retention_days == 0 {
        return true;
    }
    let Ok(meta) = std::fs::metadata(file_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let modified_dt: DateTime<Utc> = modified.into();
    let cutoff = now - Duration::days(i64::from(policy.retention_days));
    modified_dt >= cutoff
}

fn move_editor_sidecar(sessions_dir: &Path, old_path: &Path, new_path: &Path) {
    let old_norm = normalize_path_string(old_path);
    let old_hash = path_hash(&old_norm);
    let old_dir = sessions_dir.join(&old_hash);
    if !old_dir.is_dir() {
        return;
    }

    let new_norm = normalize_path_string(new_path);
    let new_hash = path_hash(&new_norm);
    let new_dir = sessions_dir.join(&new_hash);
    let manifest_path = old_dir.join("manifest.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        return;
    };
    let Ok(mut manifest) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(signature) = PersistedFileSignature::from_path(new_path) else {
        return;
    };

    if let Some(obj) = manifest.as_object_mut() {
        obj.insert(
            "sourceFilePath".to_string(),
            serde_json::Value::String(new_norm),
        );
        obj.insert(
            "sourceFilePathHash".to_string(),
            serde_json::Value::String(new_hash),
        );
        if let Ok(sig_val) = serde_json::to_value(&signature) {
            obj.insert("sourceSignature".to_string(), sig_val);
        }
        obj.insert(
            "updatedAt".to_string(),
            serde_json::Value::String(format_utc(Utc::now())),
        );
    }

    if old_dir != new_dir {
        if new_dir.exists() {
            let _ = std::fs::remove_dir_all(&new_dir);
        }
        if std::fs::rename(&old_dir, &new_dir).is_err() {
            return;
        }
    }

    let dest_manifest = new_dir.join("manifest.json");
    if let Ok(serialized) = serde_json::to_string_pretty(&manifest) {
        let _ = std::fs::write(dest_manifest, serialized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::DatabaseManager;
    use crate::history::{CaptureHistoryRecord, CaptureHistoryType};
    use crate::recording_metadata::{MouseSample, RecordingMetadata};
    use snapshotty_core::Size;

    fn test_paths(root: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(root.join("config"), root.join("data"), root.join("state"))
    }

    #[test]
    fn resolve_save_dir_and_recording_plan() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let export_dir = dir.path().join("Pictures/Snapshotty");

        assert_eq!(
            TempCaptureManager::resolve_save_directory(
                CaptureKind::Screenshot,
                true,
                &export_dir,
                &paths
            ),
            export_dir
        );
        assert_eq!(
            TempCaptureManager::resolve_save_directory(
                CaptureKind::Screenshot,
                false,
                &export_dir,
                &paths
            ),
            paths.captures_dir()
        );

        let plan =
            TempCaptureManager::make_recording_save_plan(false, &export_dir, &paths).unwrap();
        assert_eq!(plan.final_directory, paths.captures_dir());
        assert!(!plan.auto_save_enabled);
        assert!(
            plan.processing_directory
                .starts_with(paths.recording_processing_dir())
        );
        assert!(plan.processing_directory.is_dir());

        TempCaptureManager::delete_recording_processing_directory(
            &plan.processing_directory,
            &paths,
        )
        .unwrap();
        assert!(!plan.processing_directory.exists());
    }

    #[test]
    fn temp_to_export_promotion_preserves_subfolders_migrates_metadata_and_prunes_empty_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let export_dir = dir.path().join("Export");

        let sub = paths.captures_dir().join("Firefox/2026");
        std::fs::create_dir_all(&sub).unwrap();
        let temp_file = sub.join("demo.mp4");
        std::fs::write(&temp_file, b"video-bytes").unwrap();

        // Save recording metadata and annotation sidecar for temp_file
        let metadata = RecordingMetadata::new(
            Size::new(1920.0, 1080.0),
            60,
            vec![MouseSample {
                time: 0.1,
                normalized_x: 0.5,
                normalized_y: 0.5,
                is_inside_capture: true,
            }],
        );
        RecordingMetadataStore::save(&metadata, &temp_file, &paths).unwrap();

        let old_hash = path_hash(&normalize_path_string(&temp_file));
        let ann_dir = paths.annotation_sessions_dir().join(&old_hash);
        std::fs::create_dir_all(&ann_dir).unwrap();
        let old_sig = PersistedFileSignature::from_path(&temp_file).unwrap();
        std::fs::write(
            ann_dir.join("manifest.json"),
            serde_json::json!({
                "sourceFilePath": normalize_path_string(&temp_file),
                "sourceFilePathHash": old_hash,
                "sourceSignature": old_sig,
                "customField": "preserved"
            })
            .to_string(),
        )
        .unwrap();

        let exported =
            TempCaptureManager::save_to_export_location(&temp_file, &export_dir, &paths).unwrap();
        assert_eq!(exported, export_dir.join("Firefox/2026/demo.mp4"));
        assert!(exported.exists());
        assert!(!temp_file.exists());

        // Empty temp subdirectories pruned, while Captures root remains
        assert!(!sub.exists());
        assert!(!paths.captures_dir().join("Firefox").exists());
        assert!(paths.captures_dir().exists());

        // Recording metadata now resolves via exported path
        assert!(
            RecordingMetadataStore::load(&temp_file, &paths)
                .unwrap()
                .is_none()
        );
        let loaded_meta = RecordingMetadataStore::load(&exported, &paths)
            .unwrap()
            .unwrap();
        assert_eq!(loaded_meta.samples_per_second, 60);

        // Annotation sidecar moved to new hash and kept customField
        let new_hash = path_hash(&normalize_path_string(&exported));
        let new_ann_dir = paths.annotation_sessions_dir().join(&new_hash);
        assert!(!ann_dir.exists());
        assert!(new_ann_dir.join("manifest.json").exists());
        let moved_manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(new_ann_dir.join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(moved_manifest["customField"], "preserved");
        assert_eq!(
            moved_manifest["sourceFilePath"],
            normalize_path_string(&exported)
        );
    }

    #[test]
    fn orphan_cleanup_preserves_history_and_clipboard_and_storage_manager_guards_active_op() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.captures_dir()).unwrap();

        let db = DatabaseManager::open(&paths.database_path()).unwrap();
        let history = CaptureHistoryStore::new(db);

        let in_history = paths.captures_dir().join("in_history.png");
        let in_clipboard = paths.captures_dir().join("in_clipboard.png");
        let orphan = paths.captures_dir().join("nested/orphan.png");
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&in_history, b"12345").unwrap();
        std::fs::write(&in_clipboard, b"123456").unwrap();
        std::fs::write(&orphan, b"1234567").unwrap();

        let now = Utc::now();
        history
            .add(&CaptureHistoryRecord {
                id: Uuid::new_v4(),
                file_path: in_history.clone(),
                file_name: "in_history.png".into(),
                capture_type: CaptureHistoryType::Screenshot,
                width: None,
                height: None,
                duration_seconds: None,
                file_size: 5,
                created_at: now,
                updated_at: now,
                thumbnail_path: None,
            })
            .unwrap();

        assert_eq!(
            CaptureStorageManager::calculate_cache_size(&paths).unwrap(),
            18
        );

        let report = TempCaptureManager::cleanup_orphaned_files(
            &paths,
            Some(&history),
            std::slice::from_ref(&in_clipboard),
            &OrphanCleanupPolicy {
                history_enabled: false,
                retention_days: 0,
            },
            now,
        )
        .unwrap();

        assert_eq!(report.preserved_history_count, 1);
        assert_eq!(report.preserved_clipboard_count, 1);
        assert_eq!(report.deleted_count, 1);
        assert!(in_history.exists());
        assert!(in_clipboard.exists());
        assert!(!orphan.exists());
        assert!(!paths.captures_dir().join("nested").exists());

        // Clear cache refuses while operation is in progress
        assert!(matches!(
            CaptureStorageManager::clear_cache(&paths, Some(&history), true),
            Err(DbError::OperationInProgress)
        ));
        assert!(in_history.exists());

        let removed = CaptureStorageManager::clear_cache(&paths, Some(&history), false).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(
            CaptureStorageManager::calculate_cache_size(&paths).unwrap(),
            0
        );
        assert!(!history.has_record_for_path(&in_history).unwrap());
    }
}
