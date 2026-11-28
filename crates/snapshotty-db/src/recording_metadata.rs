use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use snapshotty_core::{Point, Rect, Size, SnapshottyPaths};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::database::Result;
use crate::history::{normalize_path, normalize_path_string};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingCoordinateSpace {
    BottomLeftNormalized,
    TopLeftNormalized,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MouseSample {
    pub time: f64,
    #[serde(rename = "normalizedX")]
    pub normalized_x: f64,
    #[serde(rename = "normalizedY")]
    pub normalized_y: f64,
    pub is_inside_capture: bool,
}

impl MouseSample {
    pub fn normalized_point(&self) -> Point {
        Point::new(self.normalized_x, self.normalized_y)
    }
}

pub struct MouseSampleInterpolator;

impl MouseSampleInterpolator {
    pub fn sample(time: f64, samples: &[MouseSample]) -> Option<MouseSample> {
        let first = samples.first()?;
        let last = samples.last()?;
        if time <= first.time {
            return Some(*first);
        }
        if time >= last.time {
            return Some(*last);
        }
        let mut low = 0usize;
        let mut high = samples.len() - 1;
        while high - low > 1 {
            let mid = (low + high) / 2;
            if samples[mid].time <= time {
                low = mid;
            } else {
                high = mid;
            }
        }
        let a = samples[low];
        let b = samples[high];
        let span = b.time - a.time;
        if span <= 0.0 {
            return Some(b);
        }
        let t = (time - a.time) / span;
        Some(MouseSample {
            time,
            normalized_x: a.normalized_x + (b.normalized_x - a.normalized_x) * t,
            normalized_y: a.normalized_y + (b.normalized_y - a.normalized_y) * t,
            is_inside_capture: if t < 0.5 {
                a.is_inside_capture
            } else {
                b.is_inside_capture
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingAudioSourceTrackRole {
    SystemAudio,
    Microphone,
}

impl RecordingAudioSourceTrackRole {
    pub fn roles(captures_system_audio: bool, captures_microphone: bool) -> Vec<Self> {
        let mut out = Vec::new();
        if captures_system_audio {
            out.push(Self::SystemAudio);
        }
        if captures_microphone {
            out.push(Self::Microphone);
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingAudioSourceTrack {
    #[serde(rename = "trackID", alias = "trackId")]
    pub track_id: i32,
    pub role: RecordingAudioSourceTrackRole,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedCursorImage {
    pub id: i32,
    pub file_name: String,
    pub hotspot: Point,
    pub point_size: Size,
    pub scale: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedCursorChange {
    pub time: f64,
    #[serde(rename = "imageID", alias = "imageId")]
    pub image_id: Option<i32>,
    pub is_hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordedClickButton {
    Left,
    Right,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordedClickPhase {
    Down,
    Up,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedClick {
    pub time: f64,
    pub button: RecordedClickButton,
    pub phase: RecordedClickPhase,
    #[serde(rename = "normalizedX")]
    pub normalized_x: f64,
    #[serde(rename = "normalizedY")]
    pub normalized_y: f64,
}

impl RecordedClick {
    pub fn normalized_point(&self) -> Point {
        Point::new(self.normalized_x, self.normalized_y)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingCursorCapture {
    #[serde(default)]
    pub images_folder_name: Option<String>,
    #[serde(default)]
    pub images: Vec<RecordedCursorImage>,
    #[serde(default)]
    pub appearance: Vec<RecordedCursorChange>,
    #[serde(default)]
    pub clicks: Vec<RecordedClick>,
}

impl RecordingCursorCapture {
    pub fn appearance_at(&self, time: f64) -> Option<&RecordedCursorChange> {
        if self.appearance.is_empty() {
            return None;
        }
        if self.appearance[0].time > time {
            return Some(&self.appearance[0]);
        }
        let mut low = 0usize;
        let mut high = self.appearance.len() - 1;
        while low < high {
            let mid = (low + high).div_ceil(2);
            if self.appearance[mid].time <= time {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        Some(&self.appearance[low])
    }

    pub fn image(&self, id: Option<i32>) -> Option<&RecordedCursorImage> {
        let id = id?;
        self.images.iter().find(|img| img.id == id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingTimeRange {
    pub start: f64,
    pub end: f64,
}

fn default_camera_shape() -> String {
    "rectangle".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingCameraSource {
    pub file_name: String,
    #[serde(default)]
    pub natural_size: Size,
    #[serde(default)]
    pub is_mirrored: bool,
    #[serde(default = "default_camera_shape")]
    pub shape: String,
    #[serde(default)]
    pub normalized_frame: Rect,
    #[serde(default)]
    pub point_size: Size,
    #[serde(default)]
    pub gaps: Vec<RecordingTimeRange>,
}

impl Default for RecordingCameraSource {
    fn default() -> Self {
        Self {
            file_name: String::new(),
            natural_size: Size::ZERO,
            is_mirrored: false,
            shape: default_camera_shape(),
            normalized_frame: Rect::ZERO,
            point_size: Size::ZERO,
            gaps: Vec::new(),
        }
    }
}

/// Kinds of sidecars owned by `RecordingMetadataStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordingSidecarKind {
    Audio,
    Camera,
    CursorImages,
    StudioSource,
}

impl RecordingSidecarKind {
    pub const ALL: [Self; 4] = [
        Self::Audio,
        Self::Camera,
        Self::CursorImages,
        Self::StudioSource,
    ];

    pub fn folder_name(self) -> &'static str {
        match self {
            Self::Audio => "AudioSources",
            Self::Camera => "CameraSources",
            Self::CursorImages => "CursorImages",
            Self::StudioSource => "StudioSources",
        }
    }

    pub fn default_extension(self) -> Option<&'static str> {
        match self {
            Self::Audio | Self::Camera | Self::StudioSource => Some("mov"),
            Self::CursorImages => None,
        }
    }
}

fn default_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

/// Recording metadata v6 supporting Studio cursor capture, camera sidecars,
/// multi-track audio sources, and coordinate-space canonicalization.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingMetadata {
    pub version: u32,
    pub coordinate_space: RecordingCoordinateSpace,
    pub capture_size: Size,
    pub samples_per_second: u32,
    pub mouse_samples: Vec<MouseSample>,
    #[serde(
        rename = "audioSourceURL",
        alias = "audio_source_file",
        skip_serializing_if = "Option::is_none"
    )]
    pub audio_source_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_source_track_roles: Vec<RecordingAudioSourceTrackRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_source_tracks: Vec<RecordingAudioSourceTrack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_capture: Option<RecordingCursorCapture>,
    pub is_cursor_baked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_source: Option<RecordingCameraSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub studio_source_file_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRecordingMetadata {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    coordinate_space: Option<RecordingCoordinateSpace>,
    capture_size: Size,
    samples_per_second: u32,
    mouse_samples: Vec<MouseSample>,
    #[serde(default, alias = "audioSourceURL")]
    audio_source_file: Option<PathBuf>,
    #[serde(default)]
    audio_source_track_roles: Vec<RecordingAudioSourceTrackRole>,
    #[serde(default)]
    audio_source_tracks: Vec<RecordingAudioSourceTrack>,
    #[serde(default)]
    cursor_capture: Option<RecordingCursorCapture>,
    #[serde(default = "default_true")]
    is_cursor_baked: bool,
    #[serde(default)]
    camera_source: Option<RecordingCameraSource>,
    #[serde(default)]
    studio_source_file_name: Option<String>,
}

impl<'de> Deserialize<'de> for RecordingMetadata {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawRecordingMetadata::deserialize(deserializer)?;
        let coordinate_space = raw.coordinate_space.unwrap_or(if raw.version >= 2 {
            RecordingCoordinateSpace::TopLeftNormalized
        } else {
            RecordingCoordinateSpace::BottomLeftNormalized
        });
        Ok(Self {
            version: raw.version,
            coordinate_space,
            capture_size: raw.capture_size,
            samples_per_second: raw.samples_per_second,
            mouse_samples: raw.mouse_samples,
            audio_source_file: raw.audio_source_file,
            audio_source_track_roles: raw.audio_source_track_roles,
            audio_source_tracks: raw.audio_source_tracks,
            cursor_capture: raw.cursor_capture,
            is_cursor_baked: raw.is_cursor_baked,
            camera_source: raw.camera_source,
            studio_source_file_name: raw.studio_source_file_name,
        })
    }
}

impl RecordingMetadata {
    pub const CURRENT_VERSION: u32 = 6;

    pub fn new(
        capture_size: Size,
        samples_per_second: u32,
        mouse_samples: Vec<MouseSample>,
    ) -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            coordinate_space: RecordingCoordinateSpace::TopLeftNormalized,
            capture_size,
            samples_per_second,
            mouse_samples,
            audio_source_file: None,
            audio_source_track_roles: Vec::new(),
            audio_source_tracks: Vec::new(),
            cursor_capture: None,
            is_cursor_baked: true,
            camera_source: None,
            studio_source_file_name: None,
        }
    }

    pub fn canonicalized_for_current_version(&self) -> Self {
        let mouse_samples = match self.coordinate_space {
            RecordingCoordinateSpace::TopLeftNormalized => self.mouse_samples.clone(),
            RecordingCoordinateSpace::BottomLeftNormalized => self
                .mouse_samples
                .iter()
                .map(|s| MouseSample {
                    time: s.time,
                    normalized_x: s.normalized_x,
                    normalized_y: (1.0 - s.normalized_y).clamp(0.0, 1.0),
                    is_inside_capture: s.is_inside_capture,
                })
                .collect(),
        };

        Self {
            version: Self::CURRENT_VERSION,
            coordinate_space: RecordingCoordinateSpace::TopLeftNormalized,
            capture_size: self.capture_size,
            samples_per_second: self.samples_per_second,
            mouse_samples,
            audio_source_file: self.audio_source_file.clone(),
            audio_source_track_roles: self.audio_source_track_roles.clone(),
            audio_source_tracks: self.audio_source_tracks.clone(),
            cursor_capture: self.cursor_capture.clone(),
            is_cursor_baked: self.is_cursor_baked,
            camera_source: self.camera_source.clone(),
            studio_source_file_name: self.studio_source_file_name.clone(),
        }
    }

    fn sidecar_references(&self) -> Vec<(RecordingSidecarKind, SidecarRef)> {
        let mut refs = Vec::new();
        if let Some(audio) = &self.audio_source_file {
            refs.push((
                RecordingSidecarKind::Audio,
                SidecarRef::Absolute(audio.clone()),
            ));
        }
        if let Some(cam) = &self.camera_source
            && !cam.file_name.is_empty()
        {
            refs.push((
                RecordingSidecarKind::Camera,
                SidecarRef::Named(cam.file_name.clone()),
            ));
        }
        if let Some(cursor) = &self.cursor_capture
            && let Some(folder) = &cursor.images_folder_name
            && !folder.is_empty()
        {
            refs.push((
                RecordingSidecarKind::CursorImages,
                SidecarRef::Named(folder.clone()),
            ));
        }
        if let Some(studio) = &self.studio_source_file_name
            && !studio.is_empty()
        {
            refs.push((
                RecordingSidecarKind::StudioSource,
                SidecarRef::Named(studio.clone()),
            ));
        }
        refs
    }
}

enum SidecarRef {
    Absolute(PathBuf),
    Named(String),
}

impl SidecarRef {
    fn resolve_inside(&self, kind_root: &Path) -> Option<PathBuf> {
        let candidate = match self {
            Self::Absolute(path) => path.clone(),
            Self::Named(name) => resolve_safe_sidecar_name(name, kind_root)?,
        };
        let norm_root = normalize_path(kind_root);
        let norm_candidate = normalize_path(&candidate);
        (norm_candidate.starts_with(&norm_root) && norm_candidate != norm_root).then_some(candidate)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataIndex {
    #[serde(default)]
    entries: Vec<MetadataIndexEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataIndexEntry {
    id: Uuid,
    last_known_path: String,
    #[serde(default)]
    stale_since: Option<DateTime<Utc>>,
}

/// Persists `RecordingMetadata` in `Captures/RecordingMetadata/` using `Entries/<uuid>.json`,
/// `index.json`, and sidecar directories (`AudioSources/`, `CameraSources/`, `CursorImages/`, `StudioSources/`).
#[derive(Debug, Default, Clone, Copy)]
pub struct RecordingMetadataStore;

impl RecordingMetadataStore {
    pub const ORPHAN_GRACE_PERIOD_SECONDS: i64 = 24 * 60 * 60;
    const ENTRIES_FOLDER: &'static str = "Entries";
    const INDEX_FILE: &'static str = "index.json";
    const LEGACY_SIDECAR_EXTENSION: &'static str = "snapshotty-recording.json";

    pub fn save(
        metadata: &RecordingMetadata,
        video_path: &Path,
        paths: &SnapshottyPaths,
    ) -> Result<()> {
        let root = paths.recording_metadata_dir();
        Self::ensure_store_dirs(&root)?;
        let mut index = Self::load_index(&root);
        let target_path = normalize_path_string(video_path);

        let entry_id = index
            .entries
            .iter()
            .find(|e| e.last_known_path == target_path)
            .map(|e| e.id)
            .unwrap_or_else(Uuid::new_v4);

        let canonical = metadata.canonicalized_for_current_version();
        let entry_path = Self::entry_path(&root, entry_id);
        let serialized = serde_json::to_string_pretty(&canonical)?;
        atomic_write(&entry_path, serialized.as_bytes())?;

        let new_entry = MetadataIndexEntry {
            id: entry_id,
            last_known_path: target_path,
            stale_since: None,
        };
        if let Some(existing) = index.entries.iter_mut().find(|e| e.id == entry_id) {
            *existing = new_entry;
        } else {
            index.entries.push(new_entry);
        }
        Self::save_index(&root, &index)?;
        Self::delete_legacy_sidecar_if_present(video_path);
        Ok(())
    }

    pub fn load(video_path: &Path, paths: &SnapshottyPaths) -> Result<Option<RecordingMetadata>> {
        let root = paths.recording_metadata_dir();
        if root.exists() {
            let mut index = Self::load_index(&root);
            let target_path = normalize_path_string(video_path);
            if let Some(pos) = index
                .entries
                .iter()
                .position(|e| e.last_known_path == target_path)
            {
                let entry_id = index.entries[pos].id;
                let entry_path = Self::entry_path(&root, entry_id);
                if !entry_path.exists() {
                    index.entries.remove(pos);
                    Self::save_index(&root, &index)?;
                    return Ok(None);
                }
                let raw = std::fs::read_to_string(&entry_path)?;
                let parsed: RecordingMetadata = serde_json::from_str(&raw)?;
                if index.entries[pos].stale_since.is_some() {
                    index.entries[pos].stale_since = None;
                    Self::save_index(&root, &index)?;
                }
                return Ok(Some(parsed.canonicalized_for_current_version()));
            }
        }

        // Check legacy adjacent sidecar `<stem>.snapshotty-recording.json` and migrate if present.
        let legacy = Self::legacy_sidecar_path(video_path);
        if legacy.exists() {
            let raw = std::fs::read_to_string(&legacy)?;
            let parsed: RecordingMetadata = serde_json::from_str(&raw)?;
            let canonical = parsed.canonicalized_for_current_version();
            Self::save(&canonical, video_path, paths)?;
            let _ = std::fs::remove_file(&legacy);
            return Ok(Some(canonical));
        }

        Ok(None)
    }

    pub fn move_association(
        old_path: &Path,
        new_path: &Path,
        paths: &SnapshottyPaths,
    ) -> Result<()> {
        let root = paths.recording_metadata_dir();
        if root.exists() {
            let mut index = Self::load_index(&root);
            let old_norm = normalize_path_string(old_path);
            let new_norm = normalize_path_string(new_path);
            if let Some(entry) = index
                .entries
                .iter_mut()
                .find(|e| e.last_known_path == old_norm)
            {
                entry.last_known_path = new_norm;
                entry.stale_since = None;
                Self::save_index(&root, &index)?;
                Self::delete_legacy_sidecar_if_present(old_path);
                Self::delete_legacy_sidecar_if_present(new_path);
                return Ok(());
            }
        }

        let legacy = Self::legacy_sidecar_path(old_path);
        if legacy.exists() {
            let raw = std::fs::read_to_string(&legacy)?;
            let parsed: RecordingMetadata = serde_json::from_str(&raw)?;
            Self::save(&parsed, new_path, paths)?;
            let _ = std::fs::remove_file(&legacy);
        }

        Ok(())
    }

    pub fn delete(video_path: &Path, paths: &SnapshottyPaths) -> Result<()> {
        let root = paths.recording_metadata_dir();
        if root.exists() {
            let mut index = Self::load_index(&root);
            let target_path = normalize_path_string(video_path);
            if let Some(pos) = index
                .entries
                .iter()
                .position(|e| e.last_known_path == target_path)
            {
                let removed = index.entries.remove(pos);
                Self::save_index(&root, &index)?;
                Self::delete_entry_and_sidecars(&root, removed.id);
            }
        }
        Self::delete_legacy_sidecar_if_present(video_path);
        Ok(())
    }

    /// Copies a file or directory (for `CursorImages`) into `RecordingMetadata/<KindFolder>/<uuid>[.<ext>]`.
    pub fn store_sidecar(
        source_path: &Path,
        kind: RecordingSidecarKind,
        paths: &SnapshottyPaths,
    ) -> Result<PathBuf> {
        let root = paths.recording_metadata_dir();
        Self::ensure_store_dirs(&root)?;
        let kind_dir = root.join(kind.folder_name());
        std::fs::create_dir_all(&kind_dir)?;

        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .or_else(|| kind.default_extension());

        let file_name = match ext {
            Some(ext) => format!("{}.{}", Uuid::new_v4(), ext),
            None => Uuid::new_v4().to_string(),
        };
        let dest = kind_dir.join(file_name);

        if source_path.is_dir() {
            copy_dir_recursive(source_path, &dest)?;
        } else {
            std::fs::copy(source_path, &dest)?;
        }
        Ok(dest)
    }

    /// Resolves a named sidecar strictly inside `RecordingMetadata/<KindFolder>/`,
    /// returning `None` if `name` would escape the folder.
    pub fn sidecar_path(
        name: &str,
        kind: RecordingSidecarKind,
        paths: &SnapshottyPaths,
    ) -> Option<PathBuf> {
        let kind_dir = paths.recording_metadata_dir().join(kind.folder_name());
        resolve_safe_sidecar_name(name, &kind_dir)
    }

    /// Sweeps `RecordingMetadata` entries whose video files no longer exist,
    /// marking missing targets with `stale_since` on first observation and removing
    /// entries + their JSON + sidecars after the 24-hour grace period.
    pub fn cleanup_orphans(paths: &SnapshottyPaths, now: DateTime<Utc>) -> Result<usize> {
        let root = paths.recording_metadata_dir();
        if !root.exists() {
            return Ok(0);
        }

        let index = Self::load_index(&root);
        let mut kept_entries = Vec::with_capacity(index.entries.len());
        let mut deleted_ids = Vec::new();
        let grace = Duration::seconds(Self::ORPHAN_GRACE_PERIOD_SECONDS);

        for entry in &index.entries {
            let entry_file = Self::entry_path(&root, entry.id);
            if !entry_file.exists() {
                deleted_ids.push(entry.id);
                continue;
            }

            let video_exists = Path::new(&entry.last_known_path).exists();
            if video_exists {
                let mut refreshed = entry.clone();
                refreshed.stale_since = None;
                kept_entries.push(refreshed);
                continue;
            }

            match entry.stale_since {
                None => {
                    let mut stale = entry.clone();
                    stale.stale_since = Some(now);
                    kept_entries.push(stale);
                }
                Some(stale_since) => {
                    if now - stale_since >= grace {
                        deleted_ids.push(entry.id);
                    } else {
                        kept_entries.push(entry.clone());
                    }
                }
            }
        }

        if kept_entries != index.entries || !deleted_ids.is_empty() {
            Self::save_index(
                &root,
                &MetadataIndex {
                    entries: kept_entries,
                },
            )?;
            for id in &deleted_ids {
                Self::delete_entry_and_sidecars(&root, *id);
            }
        }

        Ok(deleted_ids.len())
    }

    fn ensure_store_dirs(root: &Path) -> Result<()> {
        std::fs::create_dir_all(root.join(Self::ENTRIES_FOLDER))?;
        for kind in RecordingSidecarKind::ALL {
            std::fs::create_dir_all(root.join(kind.folder_name()))?;
        }
        Ok(())
    }

    fn entry_path(root: &Path, id: Uuid) -> PathBuf {
        root.join(Self::ENTRIES_FOLDER).join(format!("{id}.json"))
    }

    fn index_path(root: &Path) -> PathBuf {
        root.join(Self::INDEX_FILE)
    }

    fn load_index(root: &Path) -> MetadataIndex {
        let index_path = Self::index_path(root);
        let Ok(raw) = std::fs::read_to_string(index_path) else {
            return MetadataIndex::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save_index(root: &Path, index: &MetadataIndex) -> Result<()> {
        let serialized = serde_json::to_string_pretty(index)?;
        atomic_write(&Self::index_path(root), serialized.as_bytes())?;
        Ok(())
    }

    fn delete_entry_and_sidecars(root: &Path, id: Uuid) {
        let entry_path = Self::entry_path(root, id);
        if let Ok(raw) = std::fs::read_to_string(&entry_path)
            && let Ok(metadata) = serde_json::from_str::<RecordingMetadata>(&raw)
        {
            for (kind, sidecar_ref) in metadata.sidecar_references() {
                let kind_root = root.join(kind.folder_name());
                if let Some(sidecar_path) = sidecar_ref.resolve_inside(&kind_root) {
                    if sidecar_path.is_dir() {
                        let _ = std::fs::remove_dir_all(sidecar_path);
                    } else if sidecar_path.exists() {
                        let _ = std::fs::remove_file(sidecar_path);
                    }
                }
            }
        }
        if entry_path.exists() {
            let _ = std::fs::remove_file(entry_path);
        }
    }

    fn legacy_sidecar_path(video_path: &Path) -> PathBuf {
        let mut os = video_path.with_extension("").into_os_string();
        os.push(".");
        os.push(Self::LEGACY_SIDECAR_EXTENSION);
        PathBuf::from(os)
    }

    fn delete_legacy_sidecar_if_present(video_path: &Path) {
        let legacy = Self::legacy_sidecar_path(video_path);
        if legacy.exists() {
            let _ = std::fs::remove_file(legacy);
        }
    }
}

fn resolve_safe_sidecar_name(name: &str, kind_root: &Path) -> Option<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return None;
    }
    let candidate = kind_root.join(name);
    let norm_root = normalize_path(kind_root);
    let norm_cand = normalize_path(&candidate);
    (norm_cand.starts_with(&norm_root) && norm_cand != norm_root).then_some(candidate)
}

fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        Uuid::new_v4()
    ));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        if src_child.is_dir() {
            copy_dir_recursive(&src_child, &dst_child)?;
        } else {
            std::fs::copy(&src_child, &dst_child)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(root: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(root.join("config"), root.join("data"), root.join("state"))
    }

    #[test]
    fn recording_metadata_v6_roundtrip_sidecars_and_24h_orphan_grace() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());

        let video_path = dir.path().join("recording.mp4");
        std::fs::write(&video_path, b"mp4").unwrap();

        let src_audio = dir.path().join("src_audio.mov");
        let src_cam = dir.path().join("src_cam.mov");
        let src_studio = dir.path().join("src_studio.mov");
        let src_cursor_dir = dir.path().join("cursor_imgs");
        std::fs::write(&src_audio, b"audio").unwrap();
        std::fs::write(&src_cam, b"cam").unwrap();
        std::fs::write(&src_studio, b"studio").unwrap();
        std::fs::create_dir_all(&src_cursor_dir).unwrap();
        std::fs::write(src_cursor_dir.join("0.png"), b"png").unwrap();

        let stored_audio =
            RecordingMetadataStore::store_sidecar(&src_audio, RecordingSidecarKind::Audio, &paths)
                .unwrap();
        let stored_cam =
            RecordingMetadataStore::store_sidecar(&src_cam, RecordingSidecarKind::Camera, &paths)
                .unwrap();
        let stored_cursor = RecordingMetadataStore::store_sidecar(
            &src_cursor_dir,
            RecordingSidecarKind::CursorImages,
            &paths,
        )
        .unwrap();
        let stored_studio = RecordingMetadataStore::store_sidecar(
            &src_studio,
            RecordingSidecarKind::StudioSource,
            &paths,
        )
        .unwrap();

        assert!(stored_audio.starts_with(paths.recording_metadata_dir().join("AudioSources")));
        assert!(stored_cam.starts_with(paths.recording_metadata_dir().join("CameraSources")));
        assert!(stored_cursor.starts_with(paths.recording_metadata_dir().join("CursorImages")));
        assert!(stored_cursor.join("0.png").exists());
        assert!(stored_studio.starts_with(paths.recording_metadata_dir().join("StudioSources")));

        // Path traversal guard on sidecar_path
        assert!(
            RecordingMetadataStore::sidecar_path("../secret", RecordingSidecarKind::Camera, &paths)
                .is_none()
        );
        assert!(
            RecordingMetadataStore::sidecar_path(
                stored_cam.file_name().unwrap().to_str().unwrap(),
                RecordingSidecarKind::Camera,
                &paths
            )
            .is_some()
        );

        let metadata = RecordingMetadata {
            version: RecordingMetadata::CURRENT_VERSION,
            coordinate_space: RecordingCoordinateSpace::BottomLeftNormalized,
            capture_size: Size::new(1920.0, 1080.0),
            samples_per_second: 60,
            mouse_samples: vec![MouseSample {
                time: 0.5,
                normalized_x: 0.25,
                normalized_y: 0.2,
                is_inside_capture: true,
            }],
            audio_source_file: Some(stored_audio.clone()),
            audio_source_track_roles: RecordingAudioSourceTrackRole::roles(true, true),
            audio_source_tracks: vec![
                RecordingAudioSourceTrack {
                    track_id: 1,
                    role: RecordingAudioSourceTrackRole::SystemAudio,
                },
                RecordingAudioSourceTrack {
                    track_id: 2,
                    role: RecordingAudioSourceTrackRole::Microphone,
                },
            ],
            cursor_capture: Some(RecordingCursorCapture {
                images_folder_name: Some(
                    stored_cursor
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ),
                images: vec![RecordedCursorImage {
                    id: 0,
                    file_name: "0.png".into(),
                    hotspot: Point::new(4.0, 4.0),
                    point_size: Size::new(24.0, 24.0),
                    scale: 2.0,
                }],
                appearance: vec![RecordedCursorChange {
                    time: 0.0,
                    image_id: Some(0),
                    is_hidden: false,
                }],
                clicks: vec![RecordedClick {
                    time: 0.5,
                    button: RecordedClickButton::Left,
                    phase: RecordedClickPhase::Down,
                    normalized_x: 0.25,
                    normalized_y: 0.8,
                }],
            }),
            is_cursor_baked: false,
            camera_source: Some(RecordingCameraSource {
                file_name: stored_cam
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                natural_size: Size::new(1280.0, 720.0),
                is_mirrored: true,
                shape: "circle".into(),
                normalized_frame: Rect::new(0.7, 0.7, 0.25, 0.25),
                point_size: Size::new(200.0, 200.0),
                gaps: vec![RecordingTimeRange {
                    start: 1.0,
                    end: 1.5,
                }],
            }),
            studio_source_file_name: Some(
                stored_studio
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
        };

        RecordingMetadataStore::save(&metadata, &video_path, &paths).unwrap();
        let loaded = RecordingMetadataStore::load(&video_path, &paths)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.version, 6);
        assert_eq!(
            loaded.coordinate_space,
            RecordingCoordinateSpace::TopLeftNormalized
        );
        // Bottom-left Y=0.2 canonicalized to top-left Y=0.8
        assert!((loaded.mouse_samples[0].normalized_y - 0.8).abs() < 1e-9);
        assert!(!loaded.is_cursor_baked);
        assert_eq!(loaded.audio_source_tracks.len(), 2);
        assert_eq!(loaded.cursor_capture.as_ref().unwrap().clicks.len(), 1);
        assert_eq!(loaded.camera_source.as_ref().unwrap().shape, "circle");
        assert!(loaded.studio_source_file_name.is_some());

        // Delete video, run orphan cleanup: first pass marks stale, keeps sidecars for 24h
        std::fs::remove_file(&video_path).unwrap();
        let t0 = Utc::now();
        assert_eq!(
            RecordingMetadataStore::cleanup_orphans(&paths, t0).unwrap(),
            0
        );
        assert!(stored_audio.exists());
        assert!(stored_cam.exists());
        assert!(stored_cursor.exists());
        assert!(stored_studio.exists());

        // Within 24h still kept
        assert_eq!(
            RecordingMetadataStore::cleanup_orphans(&paths, t0 + Duration::hours(23)).unwrap(),
            0
        );
        assert!(stored_audio.exists());

        // At 24h+ entry and all sidecars are deleted
        assert_eq!(
            RecordingMetadataStore::cleanup_orphans(&paths, t0 + Duration::hours(24)).unwrap(),
            1
        );
        assert!(!stored_audio.exists());
        assert!(!stored_cam.exists());
        assert!(!stored_cursor.exists());
        assert!(!stored_studio.exists());
    }
}
