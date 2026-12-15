use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snapshotty_annotate::{CanvasEffects, PersistedFileSignature};
use snapshotty_core::SnapshottyPaths;
use snapshotty_db::RecordingMetadata;
use uuid::Uuid;

use crate::state::{ExportSettings, VideoEditorState};
use crate::studio::{
    SpeedSegment, VideoEditorCameraSettings, VideoEditorCaptions, VideoEditorCursorSettings,
    VideoEditorMotionBlurSettings,
};
use crate::timeline::TimelineClip;
use crate::zoom_autofocus::{ZoomCalculator, ZoomSegment};

pub const VIDEO_EDITOR_SESSION_SCHEMA_VERSION: u32 = 1;

fn default_transition_duration() -> f64 {
    ZoomCalculator::DEFAULT_TRANSITION_DURATION
}

/// Editable authoring recipe + unrendered master snapshot path restored when reopening an exported video.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoEditorSessionData {
    pub source_snapshot_path: PathBuf,
    pub recording_metadata: Option<RecordingMetadata>,
    pub clips: Vec<TimelineClip>,
    pub zoom_segments: Vec<ZoomSegment>,
    pub zoom_transition_duration: f64,
    pub speed_segments: Vec<SpeedSegment>,
    pub canvas_effects: CanvasEffects,
    pub export_settings: ExportSettings,
    pub is_muted: bool,
    pub cursor_settings: Option<VideoEditorCursorSettings>,
    pub camera_settings: Option<VideoEditorCameraSettings>,
    pub captions: Option<VideoEditorCaptions>,
    pub motion_blur_settings: Option<VideoEditorMotionBlurSettings>,
    /// GIF in/out points `(start, end)` in seconds (GIF sessions only).
    pub gif_trim: Option<(f64, f64)>,
}

impl VideoEditorSessionData {
    pub fn from_state(state: &VideoEditorState, source_snapshot_path: PathBuf) -> Self {
        Self {
            source_snapshot_path,
            recording_metadata: state.recording_metadata.clone(),
            clips: state.clips.clone(),
            zoom_segments: state.zoom_segments.clone(),
            zoom_transition_duration: state.zoom_transition_duration,
            speed_segments: state.speed_segments.clone(),
            canvas_effects: state.canvas_effects.clone(),
            export_settings: state.export_settings.clone(),
            is_muted: state.is_muted,
            cursor_settings: state
                .has_editable_cursor()
                .then(|| state.cursor_settings.clone()),
            camera_settings: state
                .has_editable_camera()
                .then(|| state.camera_settings.clone()),
            captions: (!state.captions.is_empty()).then(|| state.captions.clone()),
            motion_blur_settings: Some(state.motion_blur_settings),
            gif_trim: state.is_gif.then(|| state.gif_trim()),
        }
    }
}

/// JSON-serializable edit state inside `manifest.json` (schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedVideoEditorEditState {
    pub clips: Vec<TimelineClip>,
    pub zoom_segments: Vec<ZoomSegment>,
    #[serde(default = "default_transition_duration")]
    pub zoom_transition_duration: f64,
    pub speed_segments: Vec<SpeedSegment>,
    pub canvas_effects: CanvasEffects,
    pub export_settings: ExportSettings,
    pub is_muted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_settings: Option<VideoEditorCursorSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_settings: Option<VideoEditorCameraSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captions: Option<VideoEditorCaptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion_blur_settings: Option<VideoEditorMotionBlurSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gif_trim: Option<(f64, f64)>,
}

impl From<&VideoEditorSessionData> for PersistedVideoEditorEditState {
    fn from(data: &VideoEditorSessionData) -> Self {
        Self {
            clips: data.clips.clone(),
            zoom_segments: data.zoom_segments.clone(),
            zoom_transition_duration: data.zoom_transition_duration,
            speed_segments: data.speed_segments.clone(),
            canvas_effects: data.canvas_effects.clone(),
            export_settings: data.export_settings.clone(),
            is_muted: data.is_muted,
            cursor_settings: data.cursor_settings.clone(),
            camera_settings: data.camera_settings.clone(),
            captions: data.captions.clone(),
            motion_blur_settings: data.motion_blur_settings,
            gif_trim: data.gif_trim,
        }
    }
}

/// Versioned manifest persisted in `VideoEditorSessions/<sha256>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedVideoEditorSession {
    pub schema_version: u32,
    pub source_file_path: String,
    pub source_file_path_hash: String,
    pub source_signature: PersistedFileSignature,
    pub source_snapshot_file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_metadata: Option<RecordingMetadata>,
    pub edit_state: PersistedVideoEditorEditState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PersistedVideoEditorSession {
    pub fn into_session_data(self, source_snapshot_path: PathBuf) -> VideoEditorSessionData {
        let mut metadata = self.recording_metadata;
        if let Some(ref mut meta) = metadata
            && meta.audio_source_file.is_some()
        {
            meta.audio_source_file = Some(source_snapshot_path.clone());
        }
        VideoEditorSessionData {
            source_snapshot_path,
            recording_metadata: metadata,
            clips: self.edit_state.clips,
            zoom_segments: self.edit_state.zoom_segments,
            zoom_transition_duration: self.edit_state.zoom_transition_duration,
            speed_segments: self.edit_state.speed_segments,
            canvas_effects: self.edit_state.canvas_effects,
            export_settings: self.edit_state.export_settings,
            is_muted: self.edit_state.is_muted,
            cursor_settings: self.edit_state.cursor_settings,
            camera_settings: self.edit_state.camera_settings,
            captions: self.edit_state.captions,
            motion_blur_settings: self.edit_state.motion_blur_settings,
            gif_trim: self.edit_state.gif_trim,
        }
    }
}

/// Pending source snapshot staged before an in-place export replaces the target media file.
#[derive(Debug, Clone)]
pub struct PreparedSourceSnapshot {
    pub directory_path: PathBuf,
    pub source_path: PathBuf,
}

/// Durable sidecar store for non-destructive Video Editor sessions under
/// `VideoEditorSessions/<sha256(normalized_path)>/`.
#[derive(Debug, Clone)]
pub struct VideoEditorSessionStore {
    root_directory: PathBuf,
}

impl VideoEditorSessionStore {
    pub fn new(root_directory: PathBuf) -> Self {
        Self { root_directory }
    }

    pub fn for_paths(paths: &SnapshottyPaths) -> Self {
        Self {
            root_directory: paths.video_editor_sessions_dir(),
        }
    }

    pub fn root_directory(&self) -> &Path {
        &self.root_directory
    }

    pub fn normalized_path(path: &Path) -> String {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(path)
        } else {
            path.to_path_buf()
        };
        abs.canonicalize()
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned()
    }

    pub fn path_hash(normalized_path: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(normalized_path.as_bytes());
        let digest = hasher.finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn session_directory(&self, path_hash: &str) -> PathBuf {
        self.root_directory.join(path_hash)
    }

    pub fn source_snapshot_file_name(source_path: &Path) -> String {
        match source_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
        {
            Some(ext) => format!("source.{ext}"),
            None => "source".to_string(),
        }
    }

    pub fn committed_source_snapshot_path(
        &self,
        target_path: &Path,
        source_path: &Path,
    ) -> PathBuf {
        let hash = Self::path_hash(&Self::normalized_path(target_path));
        self.session_directory(&hash)
            .join(Self::source_snapshot_file_name(source_path))
    }

    /// Loads the saved session only if `manifest.json` is valid, `source_signature` matches
    /// the current media file on disk, and the private source snapshot file exists.
    pub fn load(&self, media_path: &Path) -> Option<VideoEditorSessionData> {
        let norm_path = Self::normalized_path(media_path);
        let hash = Self::path_hash(&norm_path);
        let dir = self.session_directory(&hash);
        let manifest = Self::read_manifest(&dir.join("manifest.json"))?;

        if manifest.schema_version != VIDEO_EDITOR_SESSION_SCHEMA_VERSION
            || manifest.source_file_path != norm_path
            || manifest.source_file_path_hash != hash
        {
            return None;
        }

        let current_sig = PersistedFileSignature::from_path(media_path)?;
        if current_sig != manifest.source_signature {
            return None;
        }

        let snapshot_path = dir.join(&manifest.source_snapshot_file_name);
        if !snapshot_path.is_file() {
            return None;
        }

        Some(manifest.into_session_data(snapshot_path))
    }

    /// Copies the unrendered master source into a pending hidden package before `target_path`
    /// is overwritten by an in-place export.
    pub fn prepare_source_snapshot(
        &self,
        source_path: &Path,
        target_path: &Path,
    ) -> Result<PreparedSourceSnapshot> {
        if !source_path.is_file() {
            anyhow::bail!(
                "source media file unavailable for session snapshot: {}",
                source_path.display()
            );
        }
        let norm_target = Self::normalized_path(target_path);
        let hash = Self::path_hash(&norm_target);
        let pending_dir = self
            .root_directory
            .join(format!(".{hash}.{}", Uuid::new_v4()));
        let file_name = Self::source_snapshot_file_name(source_path);
        let pending_source = pending_dir.join(file_name);

        fs::create_dir_all(&pending_dir)?;
        if let Err(err) = fs::copy(source_path, &pending_source) {
            let _ = fs::remove_dir_all(&pending_dir);
            return Err(err.into());
        }

        Ok(PreparedSourceSnapshot {
            directory_path: pending_dir,
            source_path: pending_source,
        })
    }

    pub fn discard_prepared_source_snapshot(&self, prepared: &PreparedSourceSnapshot) {
        if prepared
            .directory_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
            && prepared.directory_path.parent() == Some(self.root_directory.as_path())
        {
            let _ = fs::remove_dir_all(&prepared.directory_path);
        }
    }

    /// Persists `session_data` keyed by `target_path`, returning the committed private snapshot path.
    pub fn persist(
        &self,
        session_data: &VideoEditorSessionData,
        target_path: &Path,
        prepared: Option<&PreparedSourceSnapshot>,
    ) -> Result<PathBuf> {
        let signature = PersistedFileSignature::from_path(target_path).with_context(|| {
            format!(
                "cannot read signature of target media file {}",
                target_path.display()
            )
        })?;

        let norm_path = Self::normalized_path(target_path);
        let hash = Self::path_hash(&norm_path);
        let dir = self.session_directory(&hash);
        let created_at =
            Self::read_manifest(&dir.join("manifest.json")).map_or_else(Utc::now, |m| m.created_at);
        let snapshot_file_name =
            Self::source_snapshot_file_name(&session_data.source_snapshot_path);

        let manifest = PersistedVideoEditorSession {
            schema_version: VIDEO_EDITOR_SESSION_SCHEMA_VERSION,
            source_file_path: norm_path,
            source_file_path_hash: hash.clone(),
            source_signature: signature,
            source_snapshot_file_name: snapshot_file_name.clone(),
            recording_metadata: session_data.recording_metadata.clone(),
            edit_state: PersistedVideoEditorEditState::from(session_data),
            created_at,
            updated_at: Utc::now(),
        };

        fs::create_dir_all(&self.root_directory)?;
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

        if let Some(prep) = prepared {
            let staged_snapshot = prep.directory_path.join(&snapshot_file_name);
            if !staged_snapshot.is_file() {
                anyhow::bail!(
                    "prepared source snapshot missing file {}",
                    snapshot_file_name
                );
            }
            write_atomic_bytes(&prep.directory_path.join("manifest.json"), &manifest_bytes)?;
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::rename(&prep.directory_path, &dir)?;
        } else if Self::is_snapshot_inside(&session_data.source_snapshot_path, &dir)
            && session_data.source_snapshot_path.is_file()
        {
            // Re-saving an existing restored session keeps the original unrendered master untouched.
            write_atomic_bytes(&dir.join("manifest.json"), &manifest_bytes)?;
        } else {
            let temp_dir = self
                .root_directory
                .join(format!(".{hash}.{}", Uuid::new_v4()));
            fs::create_dir_all(&temp_dir)?;
            let copy_res = (|| -> Result<()> {
                fs::copy(
                    &session_data.source_snapshot_path,
                    temp_dir.join(&snapshot_file_name),
                )?;
                write_atomic_bytes(&temp_dir.join("manifest.json"), &manifest_bytes)?;
                if dir.exists() {
                    fs::remove_dir_all(&dir)?;
                }
                fs::rename(&temp_dir, &dir)?;
                Ok(())
            })();
            if copy_res.is_err() {
                let _ = fs::remove_dir_all(&temp_dir);
            }
            copy_res?;
        }

        Ok(dir.join(snapshot_file_name))
    }

    /// Re-keys an existing session package when a temporary capture is promoted or renamed
    /// from `old_path` to `new_path`.
    pub fn move_session(&self, old_path: &Path, new_path: &Path) -> Result<bool> {
        let old_norm = Self::normalized_path(old_path);
        let old_hash = Self::path_hash(&old_norm);
        let old_dir = self.session_directory(&old_hash);
        if !old_dir.exists() {
            return Ok(false);
        }

        let Some(new_sig) = PersistedFileSignature::from_path(new_path) else {
            return Ok(false);
        };
        let Some(mut manifest) = Self::read_manifest(&old_dir.join("manifest.json")) else {
            return Ok(false);
        };

        let new_norm = Self::normalized_path(new_path);
        let new_hash = Self::path_hash(&new_norm);
        let new_dir = self.session_directory(&new_hash);

        manifest.source_file_path = new_norm;
        manifest.source_file_path_hash = new_hash;
        manifest.source_signature = new_sig;
        manifest.updated_at = Utc::now();
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

        fs::create_dir_all(&self.root_directory)?;
        if old_dir == new_dir {
            write_atomic_bytes(&old_dir.join("manifest.json"), &manifest_bytes)?;
        } else {
            if new_dir.exists() {
                fs::remove_dir_all(&new_dir)?;
            }
            fs::rename(&old_dir, &new_dir)?;
            write_atomic_bytes(&new_dir.join("manifest.json"), &manifest_bytes)?;
        }
        Ok(true)
    }

    pub fn delete_session(&self, media_path: &Path) -> Result<()> {
        let hash = Self::path_hash(&Self::normalized_path(media_path));
        let dir = self.session_directory(&hash);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    pub fn delete_all_sessions(&self) -> Result<()> {
        if self.root_directory.exists() {
            fs::remove_dir_all(&self.root_directory)?;
        }
        Ok(())
    }

    /// Removes session packages whose media path is not in `active_paths` or whose signature no longer matches.
    pub fn cleanup_keeping(&self, active_paths: &HashSet<PathBuf>) -> Result<usize> {
        if !self.root_directory.exists() {
            return Ok(0);
        }
        let active_norms: HashSet<String> = active_paths
            .iter()
            .map(|p| Self::normalized_path(p))
            .collect();
        let mut removed = 0usize;

        for entry in fs::read_dir(&self.root_directory)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(manifest) = Self::read_manifest(&path.join("manifest.json")) else {
                let _ = fs::remove_dir_all(&path);
                removed += 1;
                continue;
            };
            let src = Path::new(&manifest.source_file_path);
            let snapshot = path.join(&manifest.source_snapshot_file_name);
            let should_keep = active_norms.contains(&manifest.source_file_path)
                && src.is_file()
                && snapshot.is_file()
                && PersistedFileSignature::from_path(src).as_ref()
                    == Some(&manifest.source_signature);
            if !should_keep {
                let _ = fs::remove_dir_all(&path);
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn is_snapshot_inside(snapshot_path: &Path, dir: &Path) -> bool {
        let Some(parent) = snapshot_path.parent() else {
            return false;
        };
        Self::normalized_path(parent) == Self::normalized_path(dir)
    }

    fn read_manifest(path: &Path) -> Option<PersistedVideoEditorSession> {
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("manifest path missing parent directory")?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        Uuid::new_v4()
    ));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}
