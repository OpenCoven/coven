//! Persistent chat-TUI settings. The on-disk form is a small JSON document at
//! `<coven_home>/chat-settings.json` so non-Coven tooling can inspect or edit
//! it without learning a custom format. Streaming and background preferences
//! share the same file.

use super::{
    ambient::{Motion, Palette},
    scenes::Scene,
};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Whether agent responses should appear chunk-by-chunk as they arrive
/// (`Live`) or be held back until the session reports completion (`Batched`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StreamingMode {
    #[default]
    Live,
    Batched,
}

impl StreamingMode {
    pub(super) fn status_label(self) -> &'static str {
        match self {
            StreamingMode::Live => "live",
            StreamingMode::Batched => "off",
        }
    }

    pub(super) fn is_live(self) -> bool {
        matches!(self, StreamingMode::Live)
    }

    pub(super) fn toggled(self) -> Self {
        match self {
            StreamingMode::Live => StreamingMode::Batched,
            StreamingMode::Batched => StreamingMode::Live,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ChatSettings {
    #[serde(default)]
    pub(super) streaming: StreamingMode,
    #[serde(default)]
    pub(super) background: Scene,
    #[serde(default)]
    pub(super) motion: Motion,
    #[serde(default)]
    pub(super) hide_art: bool,
    #[serde(default)]
    pub(super) palette: Palette,
}

pub(super) fn settings_path(coven_home: &Path) -> PathBuf {
    coven_home.join("chat-settings.json")
}

fn temporary_settings_path(coven_home: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    coven_home.join(format!(
        ".chat-settings.json.{}.{}.tmp",
        std::process::id(),
        nanos
    ))
}

/// Load settings from disk, falling back to defaults on any error. The TUI
/// uses this on startup, so an unreadable or partially-written file must not
/// stop the chat from coming up — it just resets to defaults silently.
pub(super) fn load_from(coven_home: &Path) -> ChatSettings {
    let path = settings_path(coven_home);
    let Ok(data) = std::fs::read(&path) else {
        return ChatSettings::default();
    };
    serde_json::from_slice(&data).unwrap_or_default()
}

/// Persist settings to disk, creating `<coven_home>` if missing. Returns the
/// underlying io error so callers can surface a system message — but they
/// must not treat it as a fatal failure (the in-memory mode is still active).
pub(super) fn save_to(coven_home: &Path, settings: &ChatSettings) -> std::io::Result<()> {
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home).map_err(std::io::Error::other)?;
    }
    let body = serde_json::to_vec_pretty(settings)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let path = settings_path(coven_home);
    let temp_path = temporary_settings_path(coven_home);
    std::fs::write(&temp_path, body)?;
    replace_settings_file(&temp_path, &path)?;
    if let Ok(dir) = std::fs::File::open(coven_home) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_settings_file(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::rename(temp_path, path)
}

#[cfg(windows)]
fn replace_settings_file(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "Kernel32")]
    extern "system" {
        #[link_name = "MoveFileExW"]
        fn move_file_ex_w(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let existing: Vec<u16> = temp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let new: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        move_file_ex_w(
            existing.as_ptr(),
            new.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_live_streaming() {
        let settings = ChatSettings::default();
        assert_eq!(settings.streaming, StreamingMode::Live);
        assert!(settings.streaming.is_live());
        assert_eq!(settings.streaming.status_label(), "live");
    }

    #[test]
    fn toggled_streaming_mode_round_trips() {
        assert_eq!(StreamingMode::Live.toggled(), StreamingMode::Batched);
        assert_eq!(StreamingMode::Batched.toggled(), StreamingMode::Live);
    }

    #[test]
    fn load_returns_defaults_when_file_missing() {
        let temp = tempfile::tempdir().unwrap();
        let loaded = load_from(temp.path());
        assert_eq!(loaded, ChatSettings::default());
    }

    #[test]
    fn save_then_load_preserves_streaming_choice() {
        let temp = tempfile::tempdir().unwrap();
        let settings = ChatSettings {
            streaming: StreamingMode::Batched,
            background: Scene::Psyche,
            motion: Motion::Silk,
            hide_art: true,
            palette: Palette::Mono,
        };
        save_to(temp.path(), &settings).expect("save settings");
        let reloaded = load_from(temp.path());
        assert_eq!(reloaded, settings);
    }

    #[test]
    fn save_overwrites_existing_settings_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = settings_path(temp.path());
        std::fs::write(&path, r#"{"streaming":"live"}"#).unwrap();

        let settings = ChatSettings {
            streaming: StreamingMode::Batched,
            background: Scene::Psyche,
            motion: Motion::Silk,
            hide_art: true,
            palette: Palette::Mono,
        };
        save_to(temp.path(), &settings).expect("overwrite existing settings");

        assert_eq!(load_from(temp.path()), settings);
    }

    #[test]
    fn retired_scenes_load_as_psyche_without_discarding_other_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = settings_path(temp.path());
        for old in ["throne", "armillary", "stag"] {
            let saved = serde_json::json!({
                "background": old, "streaming": "batched", "motion": "silk",
                "palette": "mono", "hide_art": true
            });
            std::fs::write(&path, saved.to_string()).unwrap();
            let settings = load_from(temp.path());
            assert_eq!(
                settings,
                ChatSettings {
                    background: Scene::Psyche,
                    streaming: StreamingMode::Batched,
                    motion: Motion::Silk,
                    palette: Palette::Mono,
                    hide_art: true
                }
            );
            save_to(temp.path(), &settings).unwrap();
            let updated: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(updated["background"], "psyche");
        }
    }

    #[test]
    fn missing_or_unknown_motion_keeps_existing_preferences_and_stays_off() {
        for data in [
            r#"{"streaming":"batched","background":"raven"}"#,
            r#"{"streaming":"batched","background":"raven","motion":"unknown"}"#,
            r#"{"streaming":"batched","background":"raven","motion":"stars"}"#,
            r#"{"streaming":"batched","background":"raven","motion":"ripple"}"#,
            r#"{"streaming":"batched","background":"raven","motion":"aurora"}"#,
        ] {
            let settings: ChatSettings = serde_json::from_str(data).unwrap();
            assert_eq!(settings.streaming, StreamingMode::Batched);
            assert_eq!(settings.background, Scene::Raven);
            assert_eq!(settings.motion, Motion::Off);
        }
    }

    #[test]
    fn corrupt_settings_file_falls_back_to_defaults() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(settings_path(temp.path()), b"not json").unwrap();
        assert_eq!(load_from(temp.path()), ChatSettings::default());
    }

    #[test]
    fn temporary_settings_path_stays_in_coven_home() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temporary_settings_path(temp.path());

        assert_eq!(temp_path.parent(), Some(temp.path()));
        assert_ne!(temp_path, settings_path(temp.path()));
    }
}
