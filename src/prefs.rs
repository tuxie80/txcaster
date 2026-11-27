use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ffmpeg::{AudioTarget, ContainerFormat, SubtitleStyle};
use crate::i18n::Lang;
use crate::theme::ThemeId;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub theme: ThemeId,
    pub lang: Lang,
    pub audio_target: AudioTarget,
    pub container_format: ContainerFormat,
    pub burn_in: bool,
    pub force_ffmpeg: bool,
    pub show_log: bool,
    pub last_manual_ip: String,
    pub subtitle_style: SubtitleStyle,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: ThemeId::ObsidianStudio,
            lang: Lang::detect_system(),
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            burn_in: false,
            force_ffmpeg: false,
            show_log: true,
            last_manual_ip: String::new(),
            subtitle_style: SubtitleStyle::default(),
        }
    }
}

fn prefs_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("TxCaster").join("preferences.json")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Library")
            .join("Application Support")
            .join("TxCaster")
            .join("preferences.json")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("txcaster").join("preferences.json");
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join(".config").join("txcaster").join("preferences.json")
    }
}

impl Preferences {
    pub fn load() -> Self {
        let path = prefs_path();
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = prefs_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }
}
