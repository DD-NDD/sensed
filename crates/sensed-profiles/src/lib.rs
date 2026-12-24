//! Multi-game TOML configuration, profile matching, and precedence resolution.
//!
//! Uses `cmdline` basename (splitting on `/` and `\`) and `environ` (`SteamAppId`,
//! `GAMEID`) filtered strictly by `uid == getuid()` so Wine/Proton executables are
//! matched accurately without hitting 15-byte `comm` truncation or `wine64-preloader`.

#![forbid(unsafe_code)]

pub mod toml_mini;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Top-level `sensed` configuration (`~/.config/sensed/config.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    /// General daemon settings.
    pub general: GeneralConfig,
    /// Virtual 4-channel audio haptics settings.
    pub audio: AudioConfig,
    /// Default haptics tuning applied when no profile overrides it.
    pub haptics: HapticsProfile,
    /// RGB lightbar synchronization settings.
    pub rgb: RgbConfig,
    /// Optional gyro extension configuration.
    pub gyro: GyroConfig,
    /// Process-based auto-switch settings.
    pub auto_switch: AutoSwitchConfig,
}

/// General daemon paths and default profile selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Profile slug used when no game matches.
    pub active_default_profile: String,
    /// Optional path to write atomic JSON status snapshots.
    pub status_json_path: Option<PathBuf>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            active_default_profile: "default".to_owned(),
            status_json_path: None,
        }
    }
}

/// `PipeWire` / `PulseAudio` virtual 4ch haptics sink configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Enable the virtual 4-channel haptics sink.
    pub enabled: bool,
    /// `PipeWire` sink node name (must remain out of default desktop routing).
    pub sink_name: String,
    /// Watchdog poll interval in milliseconds.
    pub watchdog_interval_ms: u64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sink_name: "sensed_dualsense_audio".to_owned(),
            watchdog_interval_ms: 2000,
        }
    }
}

/// RGB lighting configuration for supported controllers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RgbConfig {
    /// Enable host-to-controller lightbar synchronization.
    pub enabled: bool,
    /// Minimum interval between RAM writes in milliseconds.
    pub min_interval_ms: u64,
    /// Per-channel delta tolerance before issuing a write.
    pub color_tolerance: u8,
    /// Per-session write ceiling (`0` = unlimited).
    pub max_rgb_writes: u64,
}

impl Default for RgbConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_interval_ms: 1500,
            color_tolerance: 12,
            max_rgb_writes: 3000,
        }
    }
}

/// Gyro / IMU configuration (extension point for optional `gyro_to_right_stick`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GyroConfig {
    /// Mode: `"passthrough"` or `"gyro_to_right_stick"`.
    pub mode: String,
    /// Sensitivity multiplier.
    pub sensitivity: f64,
    /// Deadzone in degrees/second.
    pub deadzone_dps: f64,
}

impl Default for GyroConfig {
    fn default() -> Self {
        Self {
            mode: "passthrough".to_owned(),
            sensitivity: 1.0,
            deadzone_dps: 1.5,
        }
    }
}

/// Automatic game-process detection settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoSwitchConfig {
    /// Enable `/proc` scanning for automatic profile selection.
    pub enabled: bool,
    /// Poll interval in milliseconds.
    pub scan_interval_ms: u64,
    /// Required matching duration before entering a game profile.
    pub enter_debounce_ms: u64,
    /// Required absent duration before exiting back to default.
    pub exit_debounce_ms: u64,
}

impl Default for AutoSwitchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scan_interval_ms: 1000,
            enter_debounce_ms: 1500,
            exit_debounce_ms: 2000,
        }
    }
}

/// Per-game haptics and trigger tuning profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct HapticsProfile {
    /// Optional human-readable profile name.
    pub name: String,
    /// Executable basenames matched from `/proc/<pid>/cmdline`.
    pub exe_names: Vec<String>,
    /// Steam App IDs matched from `SteamAppId` / `GAMEID` env vars.
    pub steam_app_ids: Vec<String>,
    /// Dual-trigger policy: `"mix"`, `"weighted_mix"`, `"priority"`, or `"firmware"`.
    pub dual_policy: String,
    /// Scale for early-zone (`< 6`) `0x21` Feedback (aiming).
    pub aim_feedback_scale: f64,
    /// Scale for deep-zone (`>= 6`) `0x21` Feedback (braking/throttle).
    pub deep_feedback_scale: f64,
    /// Scale for `0x25` Weapon snap impulse.
    pub weapon_snap_scale: f64,
    /// Grip duck multiplier while any trigger is active (`0.1..=1.0`).
    pub grip_trigger_duck: f64,
    /// Per-grip RMS thermal limiter ceiling (`10.0..=112.0`).
    pub rms_target: f64,
    /// Mix classic rumble with active PCM instead of masking it.
    pub mix_rumble_with_pcm: bool,
    /// Linear PCM gain multiplier.
    pub pcm_scale: f64,
    /// Linear classic rumble gain multiplier.
    pub rumble_scale: f64,
    /// Enable dual-harmonic transient texture shaping.
    pub rumble_texture: bool,
    /// Power-law gamma boost for short/medium impulses.
    pub rumble_gamma: f64,
    /// Hold window in milliseconds.
    pub rumble_texture_hold_ms: f64,
    /// Enable floating-point Slow Makeup AGC.
    pub auto_gain: bool,
    /// Minimum AGC gain multiplier.
    pub auto_gain_min: f64,
    /// Maximum AGC gain multiplier.
    pub auto_gain_max: f64,
    /// Fraction of `rms_target` targeted by AGC on active blocks.
    pub auto_gain_target_ratio: f64,
    /// Enable C1 `tanh` soft-knee clamping (`84 -> 112`).
    pub soft_knee_limiter: bool,
    /// Enable optional 2 kHz peaking EQ to tame physical VCM chassis resonance.
    pub vcm_eq_enabled: bool,
    /// Peaking EQ center frequency in Hz (`30.0..=400.0`).
    pub vcm_eq_freq_hz: f64,
    /// Peaking EQ gain in dB (`-12.0..=6.0`).
    pub vcm_eq_gain_db: f64,
    /// Peaking EQ quality factor `Q` (`0.5..=8.0`).
    pub vcm_eq_q: f64,
}

impl Default for HapticsProfile {
    fn default() -> Self {
        Self {
            name: "default".to_owned(),
            exe_names: Vec::new(),
            steam_app_ids: Vec::new(),
            dual_policy: "weighted_mix".to_owned(),
            aim_feedback_scale: 0.0,
            deep_feedback_scale: 1.0,
            weapon_snap_scale: 1.4,
            grip_trigger_duck: 1.0,
            rms_target: 65.0,
            mix_rumble_with_pcm: true,
            pcm_scale: 1.0,
            rumble_scale: 1.0,
            rumble_texture: true,
            rumble_gamma: 0.5,
            rumble_texture_hold_ms: 80.0,
            auto_gain: true,
            auto_gain_min: 0.5,
            auto_gain_max: 4.0,
            auto_gain_target_ratio: 0.55,
            soft_knee_limiter: true,
            vcm_eq_enabled: false,
            vcm_eq_freq_hz: 65.0,
            vcm_eq_gain_db: -4.0,
            vcm_eq_q: 2.0,
        }
    }
}

/// Source that selected the active profile (ordered by precedence).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSource {
    /// Global default fallback.
    Default,
    /// Automatic `/proc` process match.
    AutoDetect,
    /// Wrapper pin (`sensed-run --profile <slug>`).
    WrapperPin,
    /// Manual CLI / IPC override.
    ManualOverride,
}

/// In-memory catalog of global config + named per-game profiles.
#[derive(Debug, Clone, Default)]
pub struct ProfileStore {
    /// Loaded global config.
    pub config: AppConfig,
    /// Map of profile slug -> profile definition.
    pub profiles: BTreeMap<String, HapticsProfile>,
}

impl ProfileStore {
    /// Loads `config_path` (falling back to built-in defaults if missing) and all `*.toml`
    /// files inside sibling `profiles/`.
    #[must_use]
    pub fn load_from_path(config_path: &Path) -> Self {
        let config = fs::read_to_string(config_path)
            .ok()
            .map_or_default(|txt| toml_mini::parse_app_config(&txt));
        let mut profiles = BTreeMap::new();
        profiles.insert("default".to_owned(), config.haptics.clone());
        if let Some(dir) = config_path.parent().map(|p| p.join("profiles"))
            && let Ok(entries) = fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                    continue;
                }
                if let (Some(slug), Ok(txt)) = (
                    path.file_stem().and_then(|s| s.to_str()),
                    fs::read_to_string(&path),
                ) {
                    let mut prof = toml_mini::parse_haptics_profile(&txt);
                    if prof.name.is_empty() || prof.name == "default" {
                        slug.clone_into(&mut prof.name);
                    }
                    profiles.insert(slug.to_owned(), prof);
                }
            }
        }
        Self { config, profiles }
    }

    /// Resolves the active profile following strict precedence:
    /// `ManualOverride` > `WrapperPin` > `AutoDetect` > `Default`.
    #[must_use]
    pub fn resolve<'a>(
        &'a self,
        manual: Option<&'a str>,
        wrapper_pin: Option<&'a str>,
        auto_match: Option<&'a str>,
    ) -> (&'a str, &'a HapticsProfile, ProfileSource) {
        if let Some(slug) = manual
            && let Some(p) = self.profiles.get(slug)
        {
            return (slug, p, ProfileSource::ManualOverride);
        }
        if let Some(slug) = wrapper_pin
            && let Some(p) = self.profiles.get(slug)
        {
            return (slug, p, ProfileSource::WrapperPin);
        }
        if let Some(slug) = auto_match
            && let Some(p) = self.profiles.get(slug)
        {
            return (slug, p, ProfileSource::AutoDetect);
        }
        let default_slug = self.config.general.active_default_profile.as_str();
        if let Some(p) = self.profiles.get(default_slug) {
            return (default_slug, p, ProfileSource::Default);
        }
        ("default", &self.config.haptics, ProfileSource::Default)
    }

    /// Matches a running process's command-line basenames and Steam App IDs to a profile slug.
    #[must_use]
    pub fn match_process(
        &self,
        exe_basenames: &[String],
        steam_app_id: Option<&str>,
    ) -> Option<&str> {
        for (slug, profile) in &self.profiles {
            if slug == "default" {
                continue;
            }
            if let Some(app_id) = steam_app_id
                && profile.steam_app_ids.iter().any(|id| id == app_id)
            {
                return Some(slug.as_str());
            }
            for exe in exe_basenames {
                if profile
                    .exe_names
                    .iter()
                    .any(|pat| pat.eq_ignore_ascii_case(exe))
                {
                    return Some(slug.as_str());
                }
            }
        }
        None
    }
}

/// Extracts executable basenames from NUL-delimited `/proc/<pid>/cmdline` bytes,
/// splitting on both `/` and `\` so Windows/Wine paths resolve cleanly.
#[must_use]
pub fn extract_cmdline_basenames(cmdline: &[u8]) -> Vec<String> {
    cmdline
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .filter_map(|part| std::str::from_utf8(part).ok())
        .filter_map(|arg| arg.rsplit(['/', '\\']).next())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Extracts `SteamAppId` (or `GAMEID`) from NUL-delimited `/proc/<pid>/environ` bytes.
#[must_use]
pub fn extract_steam_app_id(environ: &[u8]) -> Option<String> {
    for part in environ.split(|&b| b == 0) {
        if let Ok(kv) = std::str::from_utf8(part) {
            if let Some(v) = kv.strip_prefix("SteamAppId=")
                && !v.is_empty()
            {
                return Some(v.to_owned());
            }
            if let Some(v) = kv.strip_prefix("GAMEID=")
                && !v.is_empty()
            {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// Scans `/proc` for processes owned by the current UID and returns the first matching profile slug.
///
/// On non-Unix targets (e.g. Windows), currently returns `None` until the
/// `CreateToolhelp32Snapshot` scanner backend is implemented.
#[cfg(unix)]
#[must_use]
pub fn scan_proc_for_profile(store: &ProfileStore) -> Option<String> {
    let my_uid = rustix::process::getuid().as_raw();
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        if fs::metadata(&proc_dir).map(|m| m.uid()).ok() != Some(my_uid) {
            continue;
        }
        let cmdline = fs::read(proc_dir.join("cmdline")).unwrap_or_default();
        let basenames = extract_cmdline_basenames(&cmdline);
        let environ = fs::read(proc_dir.join("environ")).unwrap_or_default();
        let app_id = extract_steam_app_id(&environ);
        if let Some(slug) = store.match_process(&basenames, app_id.as_deref()) {
            return Some(slug.to_owned());
        }
    }
    None
}

/// Parses Windows `tasklist /FO CSV /NH` output into executable basenames.
#[must_use]
pub fn extract_tasklist_names(csv: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in csv.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('"')
            && let Some(end) = rest.find('"')
        {
            let image = &rest[..end];
            if !image.is_empty() {
                out.push(image.to_owned());
            }
        }
    }
    out
}

/// Scans running Windows processes via `tasklist /FO CSV /NH` and returns the first matching profile slug.
#[cfg(windows)]
#[must_use]
pub fn scan_proc_for_profile(store: &ProfileStore) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let csv = String::from_utf8_lossy(&output.stdout);
    let names = extract_tasklist_names(&csv);
    store.match_process(&names, None).map(str::to_owned)
}

/// Fallback placeholder on targets other than Unix or Windows.
#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn scan_proc_for_profile(_store: &ProfileStore) -> Option<String> {
    None
}

/// Returns `true` when `slug` matches `[a-zA-Z0-9_-]+` (path-traversal safe).
#[must_use]
pub fn validate_profile_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Saves a [`HapticsProfile`] atomically using the pure-Rust comment-preserving patcher.
///
/// `"default"` updates `[haptics]` inside `config_path`; other slugs update
/// sibling `profiles/<slug>.toml` (creating it if missing).
///
/// # Errors
/// Returns an `io::Error` if `slug` is invalid or disk write fails.
pub fn save_profile_to_disk(
    config_path: &Path,
    slug: &str,
    prof: &HapticsProfile,
) -> std::io::Result<std::path::PathBuf> {
    if !validate_profile_slug(slug) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid_slug",
        ));
    }
    let (target, content) = if slug == "default" {
        let orig = match fs::read_to_string(config_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        (
            config_path.to_path_buf(),
            toml_mini::patch_toml_haptics(&orig, prof, true),
        )
    } else {
        let dir = config_path.parent().map_or_else(
            || std::path::PathBuf::from("profiles"),
            |p| p.join("profiles"),
        );
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{slug}.toml"));
        let next = if let Ok(orig) = fs::read_to_string(&path) {
            toml_mini::patch_toml_haptics(&orig, prof, false)
        } else {
            toml_mini::format_new_profile_toml(slug, prof)
        };
        (path, next)
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_slug_and_roundtrips_comment_preserving_patch() {
        assert!(validate_profile_slug("action-shooter_2"));
        assert!(!validate_profile_slug(""));
        assert!(!validate_profile_slug("../evil"));
        assert!(!validate_profile_slug("a/b"));

        let mut prof = toml_mini::parse_haptics_profile(include_str!(
            "../../../examples/profiles/action-shooter.toml"
        ));
        toml_mini::tune_haptics_kv(&mut prof, "rms_target", "72.5").expect("tune");
        assert!(toml_mini::tune_haptics_kv(&mut prof, "rms_target", "NaN").is_err());
        assert!(toml_mini::tune_haptics_kv(&mut prof, "dual_policy", "bogus").is_err());

        let orig = "# my game comment\nname = \"action-shooter\"\nrms_target = 85.0 # loud\n";
        let patched = toml_mini::patch_toml_haptics(orig, &prof, false);
        assert!(patched.contains("# my game comment"));
        assert!(patched.contains("rms_target = 72.5  # loud"));
        let reparsed = toml_mini::parse_haptics_profile(&patched);
        assert!((reparsed.rms_target - 72.5).abs() < 1e-6);

        let cfg_orig = "[general]\nactive_default_profile = \"default\"\n\n[haptics]\nrms_target = 65.0 # base\n";
        let cfg_patched = toml_mini::patch_toml_haptics(cfg_orig, &prof, true);
        assert!(cfg_patched.contains("[haptics]"));
        assert!(cfg_patched.contains("rms_target = 72.5  # base"));
    }

    #[test]
    fn parses_windows_tasklist_csv_output() {
        let csv = "\"explorer.exe\",\"1234\",\"Console\",\"1\",\"90,000 K\"\r\n\"shooter.exe\",\"5678\",\"Console\",\"1\",\"420,000 K\"\r\n";
        let names = extract_tasklist_names(csv);
        assert_eq!(names, vec!["explorer.exe", "shooter.exe"]);
    }

    #[test]
    fn parses_wine_cmdline_and_resolves_precedence() {
        let cmdline = b"Z:\\games\\Action\\launcher.exe\0run\0Z:\\games\\Action\\mygame.exe\0";
        let names = extract_cmdline_basenames(cmdline);
        assert!(names.iter().any(|n| n == "mygame.exe"));
        assert!(names.iter().any(|n| n == "launcher.exe"));

        let env = b"FOO=bar\0SteamAppId=1817070\0";
        assert_eq!(extract_steam_app_id(env).as_deref(), Some("1817070"));

        let mut store = ProfileStore::default();
        store.profiles.insert(
            "action".to_owned(),
            HapticsProfile {
                exe_names: vec!["mygame.exe".to_owned()],
                ..HapticsProfile::default()
            },
        );
        store.profiles.insert(
            "spiderman".to_owned(),
            HapticsProfile {
                steam_app_ids: vec!["1817070".to_owned()],
                ..HapticsProfile::default()
            },
        );
        assert_eq!(store.match_process(&names, None), Some("action"));
        assert_eq!(store.match_process(&[], Some("1817070")), Some("spiderman"));

        let (slug, _, src) = store.resolve(Some("spiderman"), Some("action"), Some("action"));
        assert_eq!(slug, "spiderman");
        assert_eq!(src, ProfileSource::ManualOverride);

        let (slug2, _, src2) = store.resolve(None, Some("action"), Some("spiderman"));
        assert_eq!(slug2, "action");
        assert_eq!(src2, ProfileSource::WrapperPin);
    }
}
