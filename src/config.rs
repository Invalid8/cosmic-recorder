//! Settings that survive restarts, stored as JSON in the user config dir.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::recorder::{Quality, SoundMix};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub mix: SoundMix,
    pub mic_device: Option<String>,
    pub system_device: Option<String>,
    pub quality: Quality,
    pub save_dir: Option<PathBuf>,
    /// Keep the recording pill visible while recording. Off by default so the
    /// recorder UI does not end up in the captured video.
    pub show_recorder: bool,
    /// Where the dock was left (center x, margin above screen bottom), so
    /// drags and pinning survive restarts.
    pub dock_pos: Option<(f32, f32)>,
    /// Keep the classic Cosmo red instead of following the COSMIC theme's
    /// accent color (the default follows the system).
    pub classic_accent: bool,
}

fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cosmic-recorder")
        .join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Best-effort: settings loss on a full disk is not worth crashing over.
    pub fn save(&self) {
        let path = config_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if let Ok(raw) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, raw);
        }
    }
}
