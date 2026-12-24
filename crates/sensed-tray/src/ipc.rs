//! Minimal async IPC client and icon/tooltip helpers for `sensed-tray`.

use crate::icon::{IconVisualState, PrimaryState, ProfileBadge};
use serde::Deserialize;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;

/// Minimal unsupported gamepad entry from `StatusSnapshot`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct UnsupportedDevice {
    #[serde(default)]
    pub vid: String,
    #[serde(default)]
    pub pid: String,
    #[serde(default)]
    pub name: String,
}

/// Subset of `sensed`'s JSON status snapshot relevant to gamers.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct DaemonStatus {
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub active_profile: String,
    #[serde(default)]
    pub profile_source: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub connection: String,
    #[serde(default)]
    pub battery_percent: Option<u8>,
    #[serde(default)]
    pub charging_state: Option<String>,
    #[serde(default)]
    pub audio_sink_ready: bool,
    #[serde(default)]
    pub audio_capture_alive: bool,
    #[serde(default)]
    pub rgb_state: String,
    #[serde(default)]
    pub unsupported_devices: Vec<UnsupportedDevice>,
    #[serde(default)]
    pub profiles: Option<Vec<String>>,
}

/// Combined live snapshot polled every 2 seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolledState {
    /// Derived icon visual state.
    pub visual: IconVisualState,
    /// Parsed daemon status when IPC is reachable.
    pub status: Option<DaemonStatus>,
    /// Loaded profile slugs.
    pub profiles: Vec<String>,
}

/// Resolves the `sensed` Unix IPC socket path.
#[cfg(unix)]
#[must_use]
pub fn ipc_socket_path() -> PathBuf {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR")
        && !rt.is_empty()
    {
        return PathBuf::from(rt).join("sensed").join("control.sock");
    }
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|rest| rest.split_whitespace().next())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "0".to_owned());
    PathBuf::from(format!("/tmp/sensed-{uid}/control.sock"))
}

/// Sends one single-line IPC command asynchronously with timeout and bounded read.
///
/// # Errors
/// Returns an `io::Error` if the daemon is unreachable or times out.
#[cfg(unix)]
pub async fn send_ipc_timeout(cmd: &str, timeout_ms: u64) -> io::Result<String> {
    tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut stream = UnixStream::connect(ipc_socket_path()).await?;
        stream.write_all(cmd.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await?;
        let mut reader = BufReader::new(stream).take(65_536);
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await?;
        Ok(line.trim().to_owned())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ipc timeout"))?
}

/// Sends an IPC command with standard 500 ms timeout.
///
/// # Errors
/// Returns an `io::Error` on failure or timeout.
#[cfg(unix)]
pub async fn send_ipc(cmd: &str) -> io::Result<String> {
    send_ipc_timeout(cmd, 500).await
}

/// Derives the icon visual state from daemon status.
#[must_use]
pub fn derive_icon_state(status: Option<&DaemonStatus>) -> IconVisualState {
    let Some(st) = status else {
        return IconVisualState::default();
    };
    let profile_badge = match st.profile_source.as_str() {
        "manual" => ProfileBadge::Manual,
        "auto" | "wrapper_pin" => ProfileBadge::AutoGame,
        _ => ProfileBadge::None,
    };
    let primary = if st.phase == "running" {
        if !st.audio_sink_ready || !st.audio_capture_alive {
            PrimaryState::Degraded
        } else if st
            .battery_percent
            .is_some_and(|p| p <= 15 && st.charging_state.as_deref() != Some("charging"))
            && st.charging_state.as_deref() != Some("full")
        {
            PrimaryState::LowBattery
        } else if st.charging_state.as_deref() == Some("charging") {
            PrimaryState::Charging { full: false }
        } else if st.charging_state.as_deref() == Some("full") {
            PrimaryState::Charging { full: true }
        } else if st.connection == "wired" {
            PrimaryState::RunningWired
        } else {
            PrimaryState::RunningWireless {
                battery_pct: st.battery_percent,
            }
        }
    } else if !st.unsupported_devices.is_empty() {
        PrimaryState::UnsupportedDetected
    } else {
        PrimaryState::Waiting
    };

    IconVisualState {
        primary,
        profile_badge,
        rgb_issue: false,
    }
}

/// Polls daemon state in a single round-trip (`status.get --with-profiles`).
#[cfg(unix)]
pub async fn poll_state(timeout_ms: u64) -> PolledState {
    let Ok(raw) = send_ipc_timeout("status.get --with-profiles", timeout_ms).await else {
        return PolledState::default();
    };
    let status = serde_json::from_str::<DaemonStatus>(&raw).ok();
    let profiles = if let Some(list) = status.as_ref().and_then(|s| s.profiles.clone()) {
        list
    } else {
        send_ipc_timeout("profile.list", timeout_ms)
            .await
            .map_or_else(
                |_| Vec::new(),
                |s| {
                    s.split(',')
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect()
                },
            )
    };
    let visual = derive_icon_state(status.as_ref());
    PolledState {
        visual,
        status,
        profiles,
    }
}

/// Strips parenthesized firmware/feature metadata and redundant vendor prefix
/// for clean Apple-style display (`"Flydigi APEX 6 Pro (k6)"` -> `"APEX 6 Pro"`).
#[must_use]
pub fn short_model_name(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return "Controller";
    }
    let no_meta = trimmed
        .split_once(" (")
        .map_or(trimmed, |(prefix, _)| prefix.trim());
    no_meta.strip_prefix("Flydigi ").unwrap_or(no_meta).trim()
}

/// Build-time crate version displayed in tray tooltips and menu headers.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Compact Apple-style about label (`sensed 0.2.2`).
#[must_use]
pub fn format_about_label() -> String {
    format!("sensed {APP_VERSION}")
}

/// Compact battery text (`80%`, `80% ⚡`, `Full`, or `12% · Low`).
#[must_use]
pub fn format_battery_status(percent: Option<u8>, charging_state: Option<&str>) -> String {
    match (percent, charging_state) {
        (_, Some("full")) => "Full".to_owned(),
        (Some(p), Some("charging")) => format!("{p}% ⚡"),
        (Some(p), _) if p <= 15 => format!("{p}% · Low"),
        (Some(p), _) => format!("{p}%"),
        (None, Some("charging")) => "Charging ⚡".to_owned(),
        (None, _) => String::new(),
    }
}

/// Formats the primary status title (clean, calm, Apple-like).
#[must_use]
pub fn format_header(status: Option<&DaemonStatus>) -> String {
    match status {
        Some(st) if st.phase == "running" => short_model_name(&st.model).to_owned(),
        Some(st) if !st.unsupported_devices.is_empty() => "Unsupported Device".to_owned(),
        Some(_) => "No Controller".to_owned(),
        None => "sensed Off".to_owned(),
    }
}

/// Formats an optional concise subtitle line (connection + battery, or alert detail).
#[must_use]
pub fn format_subtitle(status: Option<&DaemonStatus>) -> Option<String> {
    let st = status?;
    if st.phase == "running" {
        if !st.audio_sink_ready || !st.audio_capture_alive {
            return Some("⚠ Audio unavailable".to_owned());
        }
        let conn = if st.connection == "wired" {
            "Wired"
        } else {
            "Wireless"
        };
        let bat = format_battery_status(st.battery_percent, st.charging_state.as_deref());
        if bat.is_empty() {
            Some(conn.to_owned())
        } else {
            Some(format!("{conn}  ·  {bat}"))
        }
    } else {
        st.unsupported_devices
            .first()
            .map(|u| format!("{} ({}:{})", u.name, u.vid, u.pid))
    }
}

/// Formats the concise menu header with a subtle leading state symbol (for platforms without row icons).
#[cfg(windows)]
#[must_use]
pub fn format_symbol_header(status: Option<&DaemonStatus>) -> String {
    let glyph = match status {
        Some(st) if st.phase == "running" && (!st.audio_sink_ready || !st.audio_capture_alive) => {
            "⚠"
        }
        Some(st) if st.phase == "running" => "●",
        Some(st) if !st.unsupported_devices.is_empty() => "⚠",
        _ => "○",
    };
    format!("{glyph}  {}", format_header(status))
}

/// Returns freedesktop icon names `(header_icon, subtitle_icon)` for KDE/Linux menus.
#[cfg(unix)]
#[must_use]
pub fn menu_status_icons(status: Option<&DaemonStatus>) -> (&'static str, Option<&'static str>) {
    match status {
        Some(st) if st.phase == "running" => {
            if !st.audio_sink_ready || !st.audio_capture_alive {
                return ("input-gaming", Some("dialog-warning"));
            }
            let bat_icon = battery_icon_name(
                st.battery_percent,
                st.charging_state.as_deref(),
                st.connection == "wired",
            );
            ("input-gaming", Some(bat_icon))
        }
        Some(st) if !st.unsupported_devices.is_empty() => ("dialog-warning", None),
        Some(_) => ("input-gaming", None),
        None => ("media-playback-pause", None),
    }
}

#[cfg(unix)]
fn battery_icon_name(
    percent: Option<u8>,
    charging_state: Option<&str>,
    wired: bool,
) -> &'static str {
    let charging = charging_state == Some("charging");
    let full = charging_state == Some("full");
    if wired && percent.is_none() {
        return "network-wired";
    }
    if full {
        return "battery-100-charged";
    }
    match (percent, charging) {
        (Some(0..=15), false) => "battery-caution",
        (Some(0..=35), true) => "battery-020-charging",
        (Some(16..=35), false) => "battery-020",
        (Some(36..=55), false) => "battery-040",
        (Some(36..=55), true) => "battery-040-charging",
        (Some(56..=75), false) => "battery-060",
        (Some(56..=75) | None, true) => "battery-060-charging",
        (Some(76..=92), false) => "battery-080",
        (Some(76..=92), true) => "battery-080-charging",
        (Some(_), false) => "battery-100",
        (Some(_), true) => "battery-100-charging",
        (None, false) => "input-gaming",
    }
}

/// Builds a short, calm Apple-style 2-line tooltip `(title, body)`.
#[must_use]
pub fn format_tooltip(state: &PolledState) -> (String, String) {
    let title = format_header(state.status.as_ref());
    let body = match state.status.as_ref() {
        Some(st) if st.phase == "running" && (!st.audio_sink_ready || !st.audio_capture_alive) => {
            "⚠ Audio unavailable".to_owned()
        }
        Some(st) if st.phase == "running" => {
            let sub = format_subtitle(Some(st)).unwrap_or_default();
            if st.active_profile.is_empty() || st.active_profile == "default" {
                sub
            } else {
                format!("{sub}  ·  {}", st.active_profile)
            }
        }
        Some(st) if !st.unsupported_devices.is_empty() => {
            format_subtitle(Some(st)).unwrap_or_else(|| "sensed".to_owned())
        }
        Some(_) => "Waiting · sensed".to_owned(),
        None => "Click to start".to_owned(),
    };
    (title, body)
}

/// Starts `sensed.service`.
#[cfg(unix)]
pub fn start_sensed_guarded() -> bool {
    run_systemctl("start");
    true
}

/// Runs `systemctl --user <verb> sensed.service` and reaps the child process cleanly.
#[cfg(unix)]
pub fn run_systemctl(verb: &str) {
    let verb = verb.to_owned();
    let _ = std::thread::Builder::new()
        .name("sensed-tray-systemctl".to_owned())
        .spawn(move || {
            let _ = Command::new("systemctl")
                .args(["--user", &verb, "sensed.service"])
                .status();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_state_and_header_are_concise_and_clear() {
        let running = DaemonStatus {
            phase: "running".to_owned(),
            model: "Flydigi APEX 6 Pro (k6, DeviceType 150)".to_owned(),
            connection: "wireless".to_owned(),
            battery_percent: Some(80),
            charging_state: Some("discharging".to_owned()),
            audio_sink_ready: true,
            audio_capture_alive: true,
            active_profile: "action-shooter".to_owned(),
            profile_source: "auto".to_owned(),
            ..DaemonStatus::default()
        };
        assert_eq!(format_header(Some(&running)), "APEX 6 Pro");
        assert_eq!(
            format_subtitle(Some(&running)).as_deref(),
            Some("Wireless  ·  80%")
        );
        assert_eq!(format_about_label(), format!("sensed {APP_VERSION}"));

        let degraded = DaemonStatus {
            audio_capture_alive: false,
            ..running
        };
        assert_eq!(
            derive_icon_state(Some(&degraded)).primary,
            PrimaryState::Degraded
        );
        assert_eq!(
            format_subtitle(Some(&degraded)).as_deref(),
            Some("⚠ Audio unavailable")
        );
        assert_eq!(format_header(None), "sensed Off");
        assert_eq!(
            format_header(Some(&DaemonStatus::default())),
            "No Controller"
        );
    }
}
