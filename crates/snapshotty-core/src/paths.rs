use std::path::{Path, PathBuf};

/// Canonical filesystem paths for Snapshotty configuration, data, sockets, and logs.
#[derive(Debug, Clone)]
pub struct SnapshottyPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl SnapshottyPaths {
    /// Resolves XDG standard directories (`~/.config/snapshotty`, `~/.local/share/snapshotty`,
    /// `~/.local/state/snapshotty`).
    pub fn resolve() -> Self {
        let config_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("~/.config"))
            .join("snapshotty");
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("~/.local/share"))
            .join("snapshotty");
        let state_dir = dirs::state_dir()
            .unwrap_or_else(|| {
                dirs::data_local_dir()
                    .unwrap_or_else(|| PathBuf::from("~/.local/share"))
                    .join("state")
            })
            .join("snapshotty");
        Self {
            config_dir,
            data_dir,
            state_dir,
        }
    }

    pub fn from_roots(config_dir: PathBuf, data_dir: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            config_dir,
            data_dir,
            state_dir,
        }
    }

    pub fn config_toml(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn preferences_json(&self) -> PathBuf {
        self.data_dir.join("preferences.json")
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("snapshotty.db")
    }

    pub fn captures_dir(&self) -> PathBuf {
        self.data_dir.join("Captures")
    }

    pub fn recording_processing_dir(&self) -> PathBuf {
        self.captures_dir().join("RecordingProcessing")
    }

    pub fn recording_metadata_dir(&self) -> PathBuf {
        self.captures_dir().join("RecordingMetadata")
    }

    pub fn automation_runs_dir(&self) -> PathBuf {
        self.captures_dir().join("AutomationRuns")
    }

    pub fn annotate_drag_dir(&self) -> PathBuf {
        self.captures_dir().join("AnnotateDrag")
    }

    pub fn pin_drags_dir(&self) -> PathBuf {
        self.captures_dir().join("PinDrags")
    }

    pub fn annotation_sessions_dir(&self) -> PathBuf {
        self.data_dir.join("AnnotationSessions")
    }

    pub fn video_editor_sessions_dir(&self) -> PathBuf {
        self.data_dir.join("VideoEditorSessions")
    }

    pub fn history_thumbnails_dir(&self) -> PathBuf {
        self.data_dir.join("HistoryThumbnails")
    }

    pub fn cloud_thumbnails_dir(&self) -> PathBuf {
        self.data_dir.join("thumbnails")
    }

    pub fn menu_bar_icon_dir(&self) -> PathBuf {
        self.data_dir.join("MenuBarIcon")
    }

    pub fn custom_menu_bar_icon(&self) -> PathBuf {
        self.menu_bar_icon_dir().join("custom.png")
    }

    pub fn cli_dir(&self) -> PathBuf {
        self.data_dir.join("CLI")
    }

    pub fn cli_captures_dir(&self) -> PathBuf {
        self.cli_dir().join("Captures")
    }

    pub fn cli_socket_path(&self) -> PathBuf {
        if let Ok(override_path) = std::env::var("SNAPSHOTTY_SOCKET") {
            let trimmed = override_path.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let primary = self.cli_dir().join("snapshotty.sock");
        // Unix domain socket paths are capped around 104-107 bytes.
        if primary.as_os_str().len() > 100 {
            if let Some(runtime_dir) = dirs::runtime_dir() {
                return runtime_dir.join("snapshotty-cli").join("snapshotty.sock");
            }
            return std::env::temp_dir()
                .join("snapshotty-cli")
                .join("snapshotty.sock");
        }
        primary
    }

    pub fn agent_work_dir(&self, kind: &str) -> PathBuf {
        self.data_dir.join("AgentWork").join(kind)
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn wallpapers_dir(&self) -> PathBuf {
        self.data_dir.join("Wallpapers")
    }

    pub fn automation_runs_log(&self) -> PathBuf {
        self.data_dir.join("automation-runs.json")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub fn default_export_dir(&self) -> PathBuf {
        dirs::picture_dir()
            .or_else(dirs::desktop_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Snapshotty")
    }

    pub fn default_recording_export_dir(&self) -> PathBuf {
        dirs::video_dir()
            .or_else(dirs::desktop_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Snapshotty")
    }

    /// Where saved captures go: the folder chosen in Settings, or the default folder for the kind
    /// of capture (Pictures for images, Videos for recordings) when none is configured.
    ///
    /// Every "save to the export folder" action uses this, so a recording lands in the same place
    /// no matter which window saved it.
    pub fn export_dir_for(&self, configured: &str, is_video: bool) -> PathBuf {
        let configured = configured.trim();
        if !configured.is_empty() {
            PathBuf::from(configured)
        } else if is_video {
            self.default_recording_export_dir()
        } else {
            self.default_export_dir()
        }
    }

    pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
        if !path.exists() {
            std::fs::create_dir_all(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod export_dir_tests {
    use super::*;

    fn paths() -> SnapshottyPaths {
        SnapshottyPaths::from_roots("/c".into(), "/d".into(), "/s".into())
    }

    #[test]
    fn configured_folder_wins_for_images_and_videos() {
        let p = paths();
        assert_eq!(
            p.export_dir_for(" /srv/shots ", false),
            PathBuf::from("/srv/shots")
        );
        assert_eq!(
            p.export_dir_for("/srv/shots", true),
            PathBuf::from("/srv/shots")
        );
    }

    #[test]
    fn empty_setting_falls_back_to_the_folder_for_the_kind() {
        let p = paths();
        assert_eq!(p.export_dir_for("  ", false), p.default_export_dir());
        assert_eq!(p.export_dir_for("", true), p.default_recording_export_dir());
    }
}
