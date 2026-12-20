use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::dlna::TVDevice;
use crate::ffmpeg::{AudioTarget, ContainerFormat, SubtitleStyle};
use crate::i18n::Lang;
use crate::mpv_player::{AudioMixMode, VideoColorSettings};
use crate::theme::ThemeId;
use crate::upscale::{LocalUpscaleSettings, TvUpscaleSettings};

pub const PORTABLE_PREFS_FILE: &str = "txcaster-preferences.json";
const MAX_RECENT_FILES: usize = 12;
const MAX_RESUME_POSITIONS: usize = 50;
const MAX_SAVED_TVS: usize = 64;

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
    #[allow(dead_code)]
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
            auto_next_episode: false,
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
    /// Clamps numeric fields and caps collection sizes after loading untrusted/edited JSON.
    pub fn sanitize(&mut self) {
        self.stream_cache_mb = self.stream_cache_mb.clamp(16, 256);
        self.local_volume = if self.local_volume.is_finite() {
            self.local_volume.clamp(0.0, 150.0)
        } else {
            100.0
        };
        self.subtitle_style.font_size = self.subtitle_style.font_size.clamp(12, 48);
        self.subtitle_style.outline = self.subtitle_style.outline.min(4);
        self.subtitle_style.margin_v = self.subtitle_style.margin_v.clamp(8, 90);
        self.local_color.brightness = self.local_color.brightness.clamp(-100, 100);
        self.local_color.contrast = self.local_color.contrast.clamp(-100, 100);
        self.local_color.saturation = self.local_color.saturation.clamp(-100, 100);
        self.local_color.gamma = self.local_color.gamma.clamp(-100, 100);
        self.local_color.hue = self.local_color.hue.clamp(-100, 100);
        self.local_color.sharpen = if self.local_color.sharpen.is_finite() {
            self.local_color.sharpen.clamp(0.0, 1.5)
        } else {
            0.0
        };
        self.local_color.desaturate = if self.local_color.desaturate.is_finite() {
            self.local_color.desaturate.clamp(0.0, 1.0)
        } else {
            0.75
        };
        if self.local_color.target_peak != 0 {
            self.local_color.target_peak = self.local_color.target_peak.clamp(100, 600);
        }
        self.local_upscale.adaptive_sharpen = if self.local_upscale.adaptive_sharpen.is_finite() {
            self.local_upscale.adaptive_sharpen.clamp(0.0, 1.8)
        } else {
            0.65
        };
        self.local_upscale.sharpen = if self.local_upscale.sharpen.is_finite() {
            self.local_upscale.sharpen.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.saved_tvs.truncate(MAX_SAVED_TVS);
        self.recent_files.retain(|s| !s.is_empty());
        self.recent_files.truncate(MAX_RECENT_FILES);
        self.resume_positions
            .retain(|k, v| !k.is_empty() && v.is_finite() && *v > 0.0);
        if self.resume_positions.len() > MAX_RESUME_POSITIONS {
            let mut keys: Vec<String> = self.resume_positions.keys().cloned().collect();
            keys.sort();
            let excess = keys.len() - MAX_RESUME_POSITIONS;
            for k in keys.into_iter().take(excess) {
                self.resume_positions.remove(&k);
            }
        }
    }

    pub fn record_recent_file(&mut self, path: &Path) {
        let key = path.to_string_lossy().into_owned();
        if key.is_empty() {
            return;
        }
        self.recent_files.retain(|p| p != &key);
        self.recent_files.insert(0, key);
        if self.recent_files.len() > MAX_RECENT_FILES {
            self.recent_files.truncate(MAX_RECENT_FILES);
        }
    }

    pub fn record_resume_position(&mut self, path: &Path, pos_sec: f64, duration_sec: f64) {
        if !pos_sec.is_finite() || !duration_sec.is_finite() {
            return;
        }
        let key = path.to_string_lossy().into_owned();
        if key.is_empty() {
            return;
        }
        if duration_sec > 30.0 && pos_sec > 10.0 && (duration_sec - pos_sec) > 15.0 {
            self.resume_positions.insert(key.clone(), pos_sec);
            if self.resume_positions.len() > MAX_RESUME_POSITIONS {
                // Deterministic eviction: evict entries NOT in recent_files first (and NEVER
                // the entry we just inserted!).
                let excess = self.resume_positions.len() - MAX_RESUME_POSITIONS;
                let mut candidates: Vec<String> = self
                    .resume_positions
                    .keys()
                    .filter(|k| *k != &key)
                    .cloned()
                    .collect();
                candidates.sort_by_key(|k| {
                    let recent_rank = self
                        .recent_files
                        .iter()
                        .position(|r| r == k)
                        .unwrap_or(usize::MAX);
                    (std::cmp::Reverse(recent_rank), k.clone())
                });
                for k in candidates.into_iter().take(excess) {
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
        self.resume_positions
            .get(key.as_ref())
            .copied()
            .filter(|&t| t.is_finite() && t > 10.0)
    }
}

fn non_empty_env_path(var: &str) -> Option<PathBuf> {
    let val = std::env::var_os(var)?;
    if val.is_empty() {
        return None;
    }
    Some(PathBuf::from(val))
}

fn user_config_prefs_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = non_empty_env_path("APPDATA").unwrap_or_else(|| PathBuf::from("."));
        base.join("TxCaster").join("preferences.json")
    }
    #[cfg(target_os = "macos")]
    {
        let home = non_empty_env_path("HOME").unwrap_or_else(|| PathBuf::from("."));
        home.join("Library")
            .join("Application Support")
            .join("TxCaster")
            .join("preferences.json")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = non_empty_env_path("XDG_CONFIG_HOME")
            && xdg.is_absolute()
        {
            return xdg.join("txcaster").join("preferences.json");
        }
        let home = non_empty_env_path("HOME").unwrap_or_else(|| PathBuf::from("."));
        home.join(".config").join("txcaster").join("preferences.json")
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".txcaster_write_test_{}_{}",
        std::process::id(),
        &Uuid::new_v4().simple().to_string()[..8]
    ));
    if fs::write(&probe, b"").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn resolve_save_path(exe_dir: Option<&Path>, fallback: PathBuf) -> PathBuf {
    // Avoid breaking macOS .app code-signing bundles by never writing inside Contents/MacOS/
    #[cfg(target_os = "macos")]
    if let Some(dir) = exe_dir
        && dir.to_string_lossy().contains(".app/Contents/MacOS")
    {
        return fallback;
    }
    if let Some(dir) = exe_dir
        && is_dir_writable(dir)
    {
        return dir.join(PORTABLE_PREFS_FILE);
    }
    fallback
}

/// Cached preferences path (probed once per process so slider drags never create/delete probe files).
fn cached_prefs_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        resolve_save_path(exe_dir.as_deref(), user_config_prefs_path())
    })
}

fn portable_prefs_candidate() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join(PORTABLE_PREFS_FILE))
}

fn parse_prefs_or_backup(path: &Path) -> Option<Preferences> {
    let raw = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Preferences>(&raw) {
        Ok(mut prefs) => {
            prefs.sanitize();
            Some(prefs)
        }
        Err(_) => {
            // Preserve unreadable/corrupt preferences file before defaults overwrite it
            let bak = path.with_extension("json.bak");
            if !bak.exists() {
                let _ = fs::copy(path, bak);
            }
            None
        }
    }
}

impl Preferences {
    pub fn load() -> Self {
        // Check our active save path first to eliminate read-only exe-dir / user-config split-brain!
        let primary = cached_prefs_path();
        if let Some(prefs) = parse_prefs_or_backup(primary) {
            return prefs;
        }
        // Fallback: migrate from an existing read-only portable file next to the exe if present
        if let Some(portable) = portable_prefs_candidate()
            && portable != *primary
            && let Some(prefs) = parse_prefs_or_backup(&portable)
        {
            return prefs;
        }
        let fallback = user_config_prefs_path();
        if fallback != *primary
            && let Some(prefs) = parse_prefs_or_backup(&fallback)
        {
            return prefs;
        }
        Self::default()
    }

    /// Atomically persists preferences (`write temp` -> `sync_all` -> `rename`) so crashes or
    /// power loss can never truncate/wipe `preferences.json`.
    pub fn save(&self) {
        let path = cached_prefs_path();
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        let tmp = parent.join(format!(
            ".prefs_{}_{}.tmp",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let write_ok = (|| -> std::io::Result<()> {
            let mut f = File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
            }
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })();
        if write_ok.is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
        if fs::rename(&tmp, path).is_err() {
            // Fallback for Windows targets where rename over an existing file can occasionally fail
            let _ = fs::write(path, json.as_bytes());
            let _ = fs::remove_file(&tmp);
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
