//! Minimal zero-dependency TOML subset parser for `sensed` config and profile files.
//!
//! Supports `[section]` headers, `#` comments, strings, booleans, integers, floats,
//! and string arrays (`["a", "b"]`).

use crate::{AppConfig, HapticsProfile};
use std::path::PathBuf;

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '#' {
            return &line[..i];
        }
    }
    line
}

fn parse_string(val: &str) -> Option<String> {
    let trimmed = val.trim();
    let inner = trimmed.strip_prefix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for (i, ch) in inner.char_indices() {
        if escaped {
            match ch {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return (i + 1 == inner.len()).then_some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn parse_string_array(val: &str) -> Option<Vec<String>> {
    let t = val.trim();
    let inner = t.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, ch) in inner.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            let item = inner[start..i].trim();
            if !item.is_empty()
                && let Some(s) = parse_string(item)
            {
                out.push(s);
            }
            start = i + 1;
        }
    }
    if in_quotes {
        return None;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty()
        && let Some(s) = parse_string(tail)
    {
        out.push(s);
    }
    Some(out)
}

fn bracket_depth(s: &str) -> i32 {
    let mut depth: i32 = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else {
            match ch {
                '"' => in_quotes = true,
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
        }
    }
    depth
}

fn expand_path_with<F>(raw: &str, lookup: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |name: &str| lookup(name).filter(|v| !v.is_empty());
    let home = non_empty("HOME");
    let xdg = |name: &str, suffix: &str| {
        non_empty(name).or_else(|| {
            home.as_deref()
                .map(|h| format!("{}/{suffix}", h.trim_end_matches('/')))
        })
    };

    if raw == "~" {
        return PathBuf::from(home.as_deref().unwrap_or(raw));
    }

    let mut input = raw;
    let mut out = String::with_capacity(raw.len());
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(ref h) = home
    {
        out.push_str(h.trim_end_matches('/'));
        out.push('/');
        input = rest;
    }

    let mut rest = input;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after_dollar = &rest[pos + 1..];
        if let Some(after_brace) = after_dollar.strip_prefix('{')
            && let Some(end) = after_brace.find('}')
        {
            let var = &after_brace[..end];
            let replacement = match var {
                "XDG_CACHE_HOME" => xdg("XDG_CACHE_HOME", ".cache"),
                "XDG_CONFIG_HOME" => xdg("XDG_CONFIG_HOME", ".config"),
                "XDG_DATA_HOME" => xdg("XDG_DATA_HOME", ".local/share"),
                "HOME" => home.clone(),
                _ => None,
            };
            if let Some(val) = replacement {
                out.push_str(&val);
            } else {
                out.push_str(&rest[pos..=(pos + 2 + end)]);
            }
            rest = &after_brace[end + 1..];
            continue;
        }

        let ident_len = after_dollar
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(after_dollar.len());
        let var = &after_dollar[..ident_len];
        let replacement = match var {
            "XDG_CACHE_HOME" => xdg("XDG_CACHE_HOME", ".cache"),
            "XDG_CONFIG_HOME" => xdg("XDG_CONFIG_HOME", ".config"),
            "XDG_DATA_HOME" => xdg("XDG_DATA_HOME", ".local/share"),
            "HOME" => home.clone(),
            _ => None,
        };
        if let Some(val) = replacement {
            out.push_str(&val);
            rest = &after_dollar[ident_len..];
        } else {
            out.push('$');
            rest = after_dollar;
        }
    }
    out.push_str(rest);
    PathBuf::from(out)
}

fn parse_bool(val: &str) -> Option<bool> {
    match val.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn set_clamped(target: &mut f64, val: &str, min: f64, max: f64) {
    if let Ok(v) = val.parse::<f64>()
        && v.is_finite()
    {
        *target = v.clamp(min, max);
    }
}

fn set_bool(target: &mut bool, val: &str) {
    if let Some(b) = parse_bool(val) {
        *target = b;
    }
}

fn set_string(target: &mut String, val: &str) {
    if let Some(s) = parse_string(val) {
        *target = s;
    }
}

fn apply_haptics_kv(p: &mut HapticsProfile, key: &str, val: &str) {
    match key {
        "name" => set_string(&mut p.name, val),
        "dual_policy" => set_string(&mut p.dual_policy, val),
        "exe_names" => {
            if let Some(arr) = parse_string_array(val) {
                p.exe_names = arr;
            }
        }
        "steam_app_ids" => {
            if let Some(arr) = parse_string_array(val) {
                p.steam_app_ids = arr;
            }
        }
        "aim_feedback_scale" => set_clamped(&mut p.aim_feedback_scale, val, 0.0, 3.5),
        "deep_feedback_scale" => set_clamped(&mut p.deep_feedback_scale, val, 0.0, 3.0),
        "weapon_snap_scale" => set_clamped(&mut p.weapon_snap_scale, val, 0.0, 2.5),
        "grip_trigger_duck" => set_clamped(&mut p.grip_trigger_duck, val, 0.1, 1.0),
        "rms_target" => set_clamped(&mut p.rms_target, val, 10.0, 112.0),
        "pcm_scale" => set_clamped(&mut p.pcm_scale, val, 0.0, 3.0),
        "rumble_scale" => set_clamped(&mut p.rumble_scale, val, 0.0, 3.0),
        "rumble_gamma" => set_clamped(&mut p.rumble_gamma, val, 0.2, 2.0),
        "rumble_texture_hold_ms" => set_clamped(&mut p.rumble_texture_hold_ms, val, 0.0, 200.0),
        "auto_gain_min" => set_clamped(&mut p.auto_gain_min, val, 0.1, 4.0),
        "auto_gain_max" => set_clamped(&mut p.auto_gain_max, val, 0.5, 6.0),
        "auto_gain_target_ratio" => set_clamped(&mut p.auto_gain_target_ratio, val, 0.15, 0.95),
        "mix_rumble_with_pcm" => set_bool(&mut p.mix_rumble_with_pcm, val),
        "rumble_texture" => set_bool(&mut p.rumble_texture, val),
        "auto_gain" => set_bool(&mut p.auto_gain, val),
        "soft_knee_limiter" => set_bool(&mut p.soft_knee_limiter, val),
        "vcm_eq_enabled" => set_bool(&mut p.vcm_eq_enabled, val),
        "vcm_eq_freq_hz" => set_clamped(&mut p.vcm_eq_freq_hz, val, 30.0, 400.0),
        "vcm_eq_gain_db" => set_clamped(&mut p.vcm_eq_gain_db, val, -12.0, 6.0),
        "vcm_eq_q" => set_clamped(&mut p.vcm_eq_q, val, 0.5, 8.0),
        _ => {}
    }
    if p.auto_gain_max < p.auto_gain_min {
        p.auto_gain_max = p.auto_gain_min;
    }
}

fn apply_config_kv<F>(cfg: &mut AppConfig, section: &str, key: &str, val: &str, lookup: &F)
where
    F: Fn(&str) -> Option<String>,
{
    match section {
        "general" => match key {
            "active_default_profile" => set_string(&mut cfg.general.active_default_profile, val),
            "status_json_path" => {
                if let Some(s) = parse_string(val) {
                    cfg.general.status_json_path = Some(expand_path_with(&s, lookup));
                }
            }
            _ => {}
        },
        "audio" => match key {
            "enabled" => set_bool(&mut cfg.audio.enabled, val),
            "sink_name" => set_string(&mut cfg.audio.sink_name, val),
            "watchdog_interval_ms" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.audio.watchdog_interval_ms = n.max(500);
                }
            }
            _ => {}
        },
        "haptics" => apply_haptics_kv(&mut cfg.haptics, key, val),
        "rgb" => match key {
            "enabled" => set_bool(&mut cfg.rgb.enabled, val),
            "min_interval_ms" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.rgb.min_interval_ms = n.max(250);
                }
            }
            "color_tolerance" => {
                if let Ok(n) = val.parse::<u8>() {
                    cfg.rgb.color_tolerance = n;
                }
            }
            "max_rgb_writes" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.rgb.max_rgb_writes = n;
                }
            }
            _ => {}
        },
        "gyro" => match key {
            "mode" => set_string(&mut cfg.gyro.mode, val),
            "sensitivity" => set_clamped(&mut cfg.gyro.sensitivity, val, 0.0, 5.0),
            "deadzone_dps" => set_clamped(&mut cfg.gyro.deadzone_dps, val, 0.0, 30.0),
            _ => {}
        },
        "auto_switch" => match key {
            "enabled" => set_bool(&mut cfg.auto_switch.enabled, val),
            "scan_interval_ms" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.auto_switch.scan_interval_ms = n.max(250);
                }
            }
            "enter_debounce_ms" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.auto_switch.enter_debounce_ms = n;
                }
            }
            "exit_debounce_ms" => {
                if let Ok(n) = val.parse::<u64>() {
                    cfg.auto_switch.exit_debounce_ms = n;
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn parse_app_config_with<F>(text: &str, lookup: &F) -> AppConfig
where
    F: Fn(&str) -> Option<String>,
{
    let mut cfg = AppConfig::default();
    let mut section = String::new();
    let mut pending_kv: Option<(String, String)> = None;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some((key, mut acc)) = pending_kv.take() {
            acc.push(' ');
            acc.push_str(line);
            if bracket_depth(&acc) > 0 {
                pending_kv = Some((key, acc));
            } else {
                apply_config_kv(&mut cfg, &section, &key, acc.trim(), lookup);
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            line[1..line.len() - 1].trim().clone_into(&mut section);
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if val.starts_with('[') && bracket_depth(val) > 0 {
                pending_kv = Some((key.to_owned(), val.to_owned()));
            } else {
                apply_config_kv(&mut cfg, &section, key, val, lookup);
            }
        }
    }
    cfg
}

/// Parses global `config.toml` text into [`AppConfig`].
#[must_use]
pub fn parse_app_config(text: &str) -> AppConfig {
    parse_app_config_with(text, &|k| std::env::var(k).ok())
}

/// Parses a per-game `profiles/<slug>.toml` text into [`HapticsProfile`].
#[must_use]
pub fn parse_haptics_profile(text: &str) -> HapticsProfile {
    let mut prof = HapticsProfile::default();
    let mut section: Option<String> = None;
    let mut pending_kv: Option<(String, String)> = None;
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some((key, mut acc)) = pending_kv.take() {
            acc.push(' ');
            acc.push_str(line);
            if bracket_depth(&acc) > 0 {
                pending_kv = Some((key, acc));
            } else if section.as_deref().is_none_or(|s| s == "haptics") {
                apply_haptics_kv(&mut prof, &key, acc.trim());
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = Some(line[1..line.len() - 1].trim().to_owned());
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if val.starts_with('[') && bracket_depth(val) > 0 {
                pending_kv = Some((key.to_owned(), val.to_owned()));
            } else if section.as_deref().is_none_or(|s| s == "haptics") {
                apply_haptics_kv(&mut prof, key, val);
            }
        }
    }
    prof
}

/// Validates and applies one live-tuning `key=val` update to a [`HapticsProfile`].
///
/// # Errors
/// Returns a concise error string if the key is unknown or the value is invalid (`NaN`/`Inf`/bad enum).
pub fn tune_haptics_kv(prof: &mut HapticsProfile, key: &str, val: &str) -> Result<(), String> {
    let trimmed = val.trim();
    match key {
        "dual_policy" => match trimmed.trim_matches('"') {
            "weighted_mix" | "priority" | "mix" | "firmware" => {
                trimmed.trim_matches('"').clone_into(&mut prof.dual_policy);
                Ok(())
            }
            _ => Err("invalid_dual_policy".to_owned()),
        },
        "mix_rumble_with_pcm"
        | "rumble_texture"
        | "auto_gain"
        | "soft_knee_limiter"
        | "vcm_eq_enabled" => {
            let b = parse_bool(trimmed).ok_or_else(|| "invalid_bool".to_owned())?;
            match key {
                "mix_rumble_with_pcm" => prof.mix_rumble_with_pcm = b,
                "rumble_texture" => prof.rumble_texture = b,
                "auto_gain" => prof.auto_gain = b,
                "soft_knee_limiter" => prof.soft_knee_limiter = b,
                "vcm_eq_enabled" => prof.vcm_eq_enabled = b,
                _ => unreachable!(),
            }
            Ok(())
        }
        "aim_feedback_scale"
        | "deep_feedback_scale"
        | "weapon_snap_scale"
        | "grip_trigger_duck"
        | "rms_target"
        | "pcm_scale"
        | "rumble_scale"
        | "rumble_gamma"
        | "rumble_texture_hold_ms"
        | "auto_gain_min"
        | "auto_gain_max"
        | "auto_gain_target_ratio"
        | "vcm_eq_freq_hz"
        | "vcm_eq_gain_db"
        | "vcm_eq_q" => {
            let v = trimmed
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| "invalid_float".to_owned())?;
            match key {
                "aim_feedback_scale" => prof.aim_feedback_scale = v.clamp(0.0, 3.5),
                "deep_feedback_scale" => prof.deep_feedback_scale = v.clamp(0.0, 3.0),
                "weapon_snap_scale" => prof.weapon_snap_scale = v.clamp(0.0, 2.5),
                "grip_trigger_duck" => prof.grip_trigger_duck = v.clamp(0.1, 1.0),
                "rms_target" => prof.rms_target = v.clamp(10.0, 112.0),
                "pcm_scale" => prof.pcm_scale = v.clamp(0.0, 3.0),
                "rumble_scale" => prof.rumble_scale = v.clamp(0.0, 3.0),
                "rumble_gamma" => prof.rumble_gamma = v.clamp(0.2, 2.0),
                "rumble_texture_hold_ms" => prof.rumble_texture_hold_ms = v.clamp(0.0, 200.0),
                "auto_gain_min" => prof.auto_gain_min = v.clamp(0.1, 4.0),
                "auto_gain_max" => prof.auto_gain_max = v.clamp(0.5, 6.0),
                "auto_gain_target_ratio" => prof.auto_gain_target_ratio = v.clamp(0.15, 0.95),
                "vcm_eq_freq_hz" => prof.vcm_eq_freq_hz = v.clamp(30.0, 400.0),
                "vcm_eq_gain_db" => prof.vcm_eq_gain_db = v.clamp(-12.0, 6.0),
                "vcm_eq_q" => prof.vcm_eq_q = v.clamp(0.5, 8.0),
                _ => unreachable!(),
            }
            if prof.auto_gain_max < prof.auto_gain_min {
                prof.auto_gain_max = prof.auto_gain_min;
            }
            Ok(())
        }
        _ => Err("unknown_tuning_key".to_owned()),
    }
}

fn format_float(v: f64) -> String {
    let s = format!("{v:.3}");
    let trimmed = s.trim_end_matches('0');
    if trimmed.ends_with('.') {
        format!("{trimmed}0")
    } else {
        trimmed.to_owned()
    }
}

fn haptics_entries(prof: &HapticsProfile) -> Vec<(&'static str, String)> {
    vec![
        ("dual_policy", format!("\"{}\"", prof.dual_policy)),
        ("aim_feedback_scale", format_float(prof.aim_feedback_scale)),
        (
            "deep_feedback_scale",
            format_float(prof.deep_feedback_scale),
        ),
        ("weapon_snap_scale", format_float(prof.weapon_snap_scale)),
        ("grip_trigger_duck", format_float(prof.grip_trigger_duck)),
        ("rms_target", format_float(prof.rms_target)),
        ("mix_rumble_with_pcm", prof.mix_rumble_with_pcm.to_string()),
        ("pcm_scale", format_float(prof.pcm_scale)),
        ("rumble_scale", format_float(prof.rumble_scale)),
        ("rumble_texture", prof.rumble_texture.to_string()),
        ("rumble_gamma", format_float(prof.rumble_gamma)),
        (
            "rumble_texture_hold_ms",
            format_float(prof.rumble_texture_hold_ms),
        ),
        ("auto_gain", prof.auto_gain.to_string()),
        ("auto_gain_min", format_float(prof.auto_gain_min)),
        ("auto_gain_max", format_float(prof.auto_gain_max)),
        (
            "auto_gain_target_ratio",
            format_float(prof.auto_gain_target_ratio),
        ),
        ("soft_knee_limiter", prof.soft_knee_limiter.to_string()),
        ("vcm_eq_enabled", prof.vcm_eq_enabled.to_string()),
        ("vcm_eq_freq_hz", format_float(prof.vcm_eq_freq_hz)),
        ("vcm_eq_gain_db", format_float(prof.vcm_eq_gain_db)),
        ("vcm_eq_q", format_float(prof.vcm_eq_q)),
    ]
}

fn format_string_array(items: &[String]) -> String {
    let escaped: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", escaped.join(", "))
}

/// Pure-Rust comment-preserving patcher updating haptics keys in TOML text.
///
/// Updates keys inside `[haptics]` if `use_haptics_section` is `true` (or if the file
/// contains a `[haptics]` header); otherwise updates top-level keys (e.g. `action-shooter.toml`).
#[must_use]
pub fn patch_toml_haptics(
    original: &str,
    prof: &HapticsProfile,
    use_haptics_section: bool,
) -> String {
    let has_haptics_section = original
        .lines()
        .any(|l| strip_comment(l).trim() == "[haptics]");
    let target_section = if use_haptics_section || has_haptics_section {
        "haptics"
    } else {
        ""
    };
    let entries = haptics_entries(prof);
    let mut updated = std::collections::HashSet::new();
    let mut section = String::new();
    let mut saw_target = target_section.is_empty();
    let mut out: Vec<String> = Vec::new();
    let mut insert_pos: Option<usize> = None;

    for raw in original.lines() {
        let stripped = strip_comment(raw).trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            if section == target_section && saw_target {
                insert_pos = Some(out.len());
            }
            stripped[1..stripped.len() - 1]
                .trim()
                .clone_into(&mut section);
            if section == target_section {
                saw_target = true;
            }
            out.push(raw.to_owned());
            continue;
        }
        if section == target_section
            && let Some((k, _)) = stripped.split_once('=')
        {
            let key = k.trim();
            if let Some((_, new_val)) = entries.iter().find(|(ek, _)| *ek == key) {
                let comment = raw
                    .find('#')
                    .map_or_default(|idx| format!("  {}", &raw[idx..]));
                out.push(format!("{key} = {new_val}{comment}"));
                updated.insert(key);
                continue;
            }
        }
        out.push(raw.to_owned());
    }

    if !saw_target {
        if !out.is_empty() && !out.last().is_some_and(String::is_empty) {
            out.push(String::new());
        }
        out.push("[haptics]".to_owned());
        insert_pos = Some(out.len());
    } else if section == target_section {
        insert_pos = Some(out.len());
    }

    let missing: Vec<String> = entries
        .iter()
        .filter(|(k, _)| !updated.contains(k))
        .map(|(k, v)| format!("{k} = {v}"))
        .collect();
    if !missing.is_empty() {
        let idx = insert_pos.unwrap_or(out.len());
        out.splice(idx..idx, missing);
    }

    let mut result = out.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// Serializes a brand-new standalone profile TOML compatible with `toml_mini`.
#[must_use]
pub fn format_new_profile_toml(slug: &str, prof: &HapticsProfile) -> String {
    let mut lines = vec![
        format!("name = \"{slug}\""),
        format!("exe_names = {}", format_string_array(&prof.exe_names)),
    ];
    for (k, v) in haptics_entries(prof) {
        lines.push(format!("{k} = {v}"));
    }
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_app_config() {
        let raw = include_str!("../../../examples/config.toml");
        let cfg = parse_app_config(raw);
        assert_eq!(cfg.general.active_default_profile, "default");
        assert!(
            cfg.general
                .status_json_path
                .as_ref()
                .is_some_and(|p| p.ends_with("sensed/status.json"))
        );
        assert!(cfg.audio.enabled);
        assert_eq!(cfg.audio.sink_name, "sensed_dualsense_audio");
        assert_eq!(cfg.audio.watchdog_interval_ms, 2000);
        assert_eq!(cfg.haptics.dual_policy, "weighted_mix");
        assert!((cfg.haptics.weapon_snap_scale - 1.4).abs() < 1e-6);
        assert!((cfg.haptics.rms_target - 65.0).abs() < 1e-6);
        assert!(cfg.haptics.auto_gain);
        assert!(cfg.haptics.soft_knee_limiter);
        assert_eq!(cfg.rgb.max_rgb_writes, 3000);
        assert_eq!(cfg.rgb.color_tolerance, 12);
        assert_eq!(cfg.gyro.mode, "passthrough");
        assert_eq!(cfg.auto_switch.enter_debounce_ms, 1500);
        assert_eq!(cfg.auto_switch.exit_debounce_ms, 2000);
    }

    #[test]
    fn parses_example_action_shooter_profile() {
        let raw = include_str!("../../../examples/profiles/action-shooter.toml");
        let prof = parse_haptics_profile(raw);
        assert_eq!(prof.name, "action-shooter");
        assert_eq!(prof.exe_names, vec!["mygame.exe", "shooter.exe"]);
        assert_eq!(prof.dual_policy, "priority");
        assert!((prof.aim_feedback_scale - 0.0).abs() < 1e-6);
        assert!((prof.weapon_snap_scale - 2.0).abs() < 1e-6);
        assert!((prof.rms_target - 85.0).abs() < 1e-6);
        assert!((prof.pcm_scale - 1.4).abs() < 1e-6);
        assert!(prof.mix_rumble_with_pcm);
        assert!(prof.rumble_texture);
        assert!((prof.rumble_texture_hold_ms - 80.0).abs() < 1e-6);
    }

    #[test]
    fn rejects_nan_and_inf_and_clamps_negative_floats() {
        let cfg = parse_app_config(
            r"
[haptics]
rms_target = NaN
weapon_snap_scale = inf
deep_feedback_scale = -inf
aim_feedback_scale = -2.5
grip_trigger_duck = -0.3

[gyro]
sensitivity = nan
deadzone_dps = infinity
",
        );
        let def = AppConfig::default();
        assert!((cfg.haptics.rms_target - def.haptics.rms_target).abs() < 1e-9);
        assert!((cfg.haptics.weapon_snap_scale - def.haptics.weapon_snap_scale).abs() < 1e-9);
        assert!((cfg.haptics.deep_feedback_scale - def.haptics.deep_feedback_scale).abs() < 1e-9);
        assert!((cfg.haptics.aim_feedback_scale - 0.0).abs() < 1e-9);
        assert!((cfg.haptics.grip_trigger_duck - 0.1).abs() < 1e-9);
        assert!((cfg.gyro.sensitivity - def.gyro.sensitivity).abs() < 1e-9);
        assert!((cfg.gyro.deadzone_dps - def.gyro.deadzone_dps).abs() < 1e-9);

        let prof = parse_haptics_profile(
            r"
rms_target = -12.5
rumble_gamma = -0.5
auto_gain_min = NaN
",
        );
        assert!((prof.rms_target - 10.0).abs() < 1e-9);
        assert!((prof.rumble_gamma - 0.2).abs() < 1e-9);
        assert!((prof.auto_gain_min - HapticsProfile::default().auto_gain_min).abs() < 1e-9);
    }

    #[test]
    fn expands_xdg_and_home_paths() {
        let explicit = |k: &str| match k {
            "XDG_CACHE_HOME" => Some("/var/tmp/cache".to_owned()),
            "XDG_CONFIG_HOME" => Some("/var/tmp/config".to_owned()),
            "XDG_DATA_HOME" => Some("/var/tmp/data".to_owned()),
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        };
        let cfg = parse_app_config_with(
            "[general]\nstatus_json_path = \"${XDG_CACHE_HOME}/sensed/status.json\"\n",
            &explicit,
        );
        assert_eq!(
            cfg.general.status_json_path,
            Some(PathBuf::from("/var/tmp/cache/sensed/status.json"))
        );

        let home_only = |k: &str| match k {
            "HOME" => Some("/home/alice/".to_owned()),
            "XDG_CACHE_HOME" => Some(String::new()),
            _ => None,
        };
        let cfg_fallback = parse_app_config_with(
            "[general]\nstatus_json_path = \"${XDG_CACHE_HOME}/sensed/status.json\"\n",
            &home_only,
        );
        assert_eq!(
            cfg_fallback.general.status_json_path,
            Some(PathBuf::from("/home/alice/.cache/sensed/status.json"))
        );

        assert_eq!(
            expand_path_with("${XDG_CONFIG_HOME}/sensed/config.toml", &home_only),
            PathBuf::from("/home/alice/.config/sensed/config.toml")
        );
        assert_eq!(
            expand_path_with("${XDG_DATA_HOME}/sensed/state.json", &home_only),
            PathBuf::from("/home/alice/.local/share/sensed/state.json")
        );
        assert_eq!(
            expand_path_with("${HOME}/sensed/status.json", &home_only),
            PathBuf::from("/home/alice/sensed/status.json")
        );
        assert_eq!(
            expand_path_with("$HOME/sensed/status.json", &home_only),
            PathBuf::from("/home/alice/sensed/status.json")
        );
        assert_eq!(
            expand_path_with("~/sensed/status.json", &home_only),
            PathBuf::from("/home/alice/sensed/status.json")
        );

        let unset = |_: &str| None;
        assert_eq!(
            expand_path_with("${XDG_CACHE_HOME}/sensed/status.json", &unset),
            PathBuf::from("${XDG_CACHE_HOME}/sensed/status.json")
        );
    }

    #[test]
    fn handles_escaped_quotes_backslashes_and_hashes() {
        assert_eq!(
            strip_comment(r#"name = "foo\\" # real comment"#).trim(),
            r#"name = "foo\\""#
        );
        assert_eq!(
            strip_comment(r#"name = "foo\" # inside" # real comment"#).trim(),
            r#"name = "foo\" # inside""#
        );
        assert_eq!(
            strip_comment(r#"name = "foo\\\" # inside" # real"#).trim(),
            r#"name = "foo\\\" # inside""#
        );

        let prof = parse_haptics_profile(
            r##"
name = "a \"#1\" \\ # kept" # stripped comment
dual_policy = "slash\\" # comment after escaped backslash
"##,
        );
        assert_eq!(prof.name, "a \"#1\" \\ # kept");
        assert_eq!(prof.dual_policy, "slash\\");
        assert_eq!(
            parse_string(r#""line1\nline2\t\"q\"\\""#).as_deref(),
            Some("line1\nline2\t\"q\"\\")
        );
        assert_eq!(parse_string(r#""unclosed\""#), None);
    }

    #[test]
    fn scopes_haptics_profile_sections() {
        let prof = parse_haptics_profile(
            r#"
name = "headerless"

[general]
name = "should_ignore_general"

[rgb]
rms_target = 100.0

[haptics]
rms_target = 92.0
weapon_snap_scale = 2.2

[gyro]
rms_target = 12.0
dual_policy = "should_ignore_gyro"
"#,
        );
        assert_eq!(prof.name, "headerless");
        assert!((prof.rms_target - 92.0).abs() < 1e-9);
        assert!((prof.weapon_snap_scale - 2.2).abs() < 1e-9);
        assert_eq!(prof.dual_policy, "weighted_mix");
    }

    #[test]
    fn parses_multiline_exe_names_arrays() {
        let prof = parse_haptics_profile(
            r##"
name = "multi"
exe_names = [ # start
  "game_one.exe", # first
  "game\"#two\".exe",
  "bracket[1].exe",
  "slash\\",
] # end
steam_app_ids = [
  "1001",
  "2002"
]
"##,
        );
        assert_eq!(
            prof.exe_names,
            vec![
                "game_one.exe",
                "game\"#two\".exe",
                "bracket[1].exe",
                "slash\\",
            ]
        );
        assert_eq!(prof.steam_app_ids, vec!["1001", "2002"]);

        let cfg = parse_app_config(
            r#"
[haptics]
exe_names = [
  "app_a.exe",
  "app_b.exe",
]
"#,
        );
        assert_eq!(cfg.haptics.exe_names, vec!["app_a.exe", "app_b.exe"]);
    }
}
