use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::dlna::TVDevice;
use crate::ffmpeg::{AudioTarget, ContainerFormat, SubtitleStyle};
use crate::i18n::Lang;
use crate::mpv_player::{AudioMixMode, VideoColorSettings};
use crate::theme::ThemeId;
use crate::upscale::{LocalUpscaleSettings, TvUpscaleSettings};

pub const PORTABLE_PREFS_FILE: &str = "txcaster-preferences.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub theme: ThemeId,
    pub lang: Lang,
    pub audio_target: AudioTarget,
    pub container_format: ContainerFormat,
    pub burn_in: bool,
    pub hdr_tonemap_burn_in: bool,
    pub force_ffmpeg: bool,
    pub auto_next_episode: bool,
    pub show_log: bool,
    pub last_manual_ip: String,
    pub stream_cache_mb: u32,
    pub show_remaining_time: bool,
    pub subtitle_style: SubtitleStyle,
    pub saved_tvs: Vec<TVDevice>,
    pub last_selected_tv_url: Option<String>,
    pub show_outro_card: bool,
    pub local_volume: f64,
    pub local_audio_mix: AudioMixMode,
    pub local_night_mode: bool,
    pub local_color: VideoColorSettings,
    pub local_upscale: LocalUpscaleSettings,
    pub tv_upscale: TvUpscaleSettings,
    pub resume_positions: HashMap<String, f64>,
    pub recent_files: Vec<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: ThemeId::CinemaAmber,
            lang: Lang::detect_system(),
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            burn_in: false,
            hdr_tonemap_burn_in: true,
            force_ffmpeg: false,
            auto_next_episode: true,
            show_log: true,
            last_manual_ip: String::new(),
            stream_cache_mb: 64,
            show_remaining_time: true,
            subtitle_style: SubtitleStyle::default(),
            saved_tvs: Vec::new(),
            last_selected_tv_url: None,
            show_outro_card: true,
            local_volume: 100.0,
            local_audio_mix: AudioMixMode::Auto,
            local_night_mode: false,
            local_color: VideoColorSettings::default(),
            local_upscale: LocalUpscaleSettings::default(),
            tv_upscale: TvUpscaleSettings::default(),
            resume_positions: HashMap::new(),
            recent_files: Vec::new(),
        }
    }
}

impl Preferences {
    pub fn record_recent_file(&mut self, path: &Path) {
        let key = path.to_string_lossy().into_owned();
        if key.is_empty() {
            return;
        }
        self.recent_files.retain(|p| p != &key);
        self.recent_files.insert(0, key);
        if self.recent_files.len() > 12 {
            self.recent_files.truncate(12);
        }
    }
    pub fn record_resume_position(&mut self, path: &Path, pos_sec: f64, duration_sec: f64) {
        let key = path.to_string_lossy().into_owned();
        if duration_sec > 30.0 && pos_sec > 10.0 && (duration_sec - pos_sec) > 15.0 {
            self.resume_positions.insert(key, pos_sec);
            if self.resume_positions.len() > 50 {
                // Keep preferences compact
                let excess = self.resume_positions.len() - 50;
                let keys: Vec<String> = self.resume_positions.keys().take(excess).cloned().collect();
                for k in keys {
                    self.resume_positions.remove(&k);
                }
            }
        } else if duration_sec > 30.0 && (duration_sec - pos_sec) <= 15.0 {
            // Finished watching — clear saved resume point
            self.resume_positions.remove(&key);
        }
    }

    pub fn get_resume_position(&self, path: &Path) -> Option<f64> {
        let key = path.to_string_lossy();
        self.resume_positions.get(key.as_ref()).copied().filter(|&t| t > 10.0)
    }
}

fn user_config_prefs_path() -> PathBuf {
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

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".txcaster_write_test_{}", std::process::id()));
    if fs::write(&probe, b"").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn resolve_save_path(exe_dir: Option<&Path>, fallback: PathBuf) -> PathBuf {
    if let Some(dir) = exe_dir
        && is_dir_writable(dir)
    {
        return dir.join(PORTABLE_PREFS_FILE);
    }
    fallback
}

fn portable_prefs_candidate() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join(PORTABLE_PREFS_FILE))
}

fn save_prefs_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    resolve_save_path(exe_dir.as_deref(), user_config_prefs_path())
}

impl Preferences {
    pub fn load() -> Self {
        if let Some(portable) = portable_prefs_candidate()
            && let Ok(raw) = fs::read_to_string(&portable)
            && let Ok(prefs) = serde_json::from_str(&raw)
        {
            return prefs;
        }
        let fallback = user_config_prefs_path();
        fs::read_to_string(fallback)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = save_prefs_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_save_path_prefers_writable_exe_dir() {
        let dir = std::env::temp_dir().join(format!("txcaster_prefs_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let fallback = PathBuf::from("fallback/preferences.json");

        let resolved = resolve_save_path(Some(&dir), fallback.clone());
        assert_eq!(resolved, dir.join(PORTABLE_PREFS_FILE));

        let missing_dir = dir.join("nonexistent_subdir");
        let resolved_fallback = resolve_save_path(Some(&missing_dir), fallback.clone());
        assert_eq!(resolved_fallback, fallback);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resume_position_records_and_clears_near_end() {
        let mut prefs = Preferences::default();
        let p = PathBuf::from(r"D:\Videos\sample.mkv");
        prefs.record_resume_position(&p, 5.0, 3600.0);
        assert_eq!(prefs.get_resume_position(&p), None);

        prefs.record_resume_position(&p, 420.5, 3600.0);
        assert_eq!(prefs.get_resume_position(&p), Some(420.5));

        prefs.record_resume_position(&p, 3592.0, 3600.0);
        assert_eq!(prefs.get_resume_position(&p), None);

        prefs.record_recent_file(&p);
        prefs.record_recent_file(Path::new(r"D:\Videos\ep2.mkv"));
        prefs.record_recent_file(&p);
        assert_eq!(prefs.recent_files.len(), 2);
        assert_eq!(prefs.recent_files[0], r"D:\Videos\sample.mkv");
    }
}
