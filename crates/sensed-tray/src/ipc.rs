//! Minimal IPC client and unified Apple-style status/menu formatting for `sensed-tray`.

use crate::icon::{IconVisualState, PrimaryState};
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

/// Maximum number of profiles shown inline before collapsing into a submenu.
pub const INLINE_PROFILE_LIMIT: usize = 6;

/// Build-time crate version shown in the menu footer.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Compact label for the `Auto` profile radio (`"Auto"` or `"Auto (Action Shooter)"`).
#[must_use]
pub fn format_auto_profile_label(status: Option<&DaemonStatus>) -> String {
    if let Some(st) = status
        && st.profile_source != "manual"
        && !st.active_profile.is_empty()
        && st.active_profile != "default"
    {
        format!("Auto ({})", humanize_profile_name(&st.active_profile))
    } else {
        "Auto".to_owned()
    }
}

/// Compact label for the collapsed Profile submenu (`"Profile"` or `"Profile (Action Shooter)"`).
#[must_use]
pub fn format_profile_submenu_label(status: Option<&DaemonStatus>) -> String {
    if let Some(st) = status
        && !st.active_profile.is_empty()
        && st.active_profile != "default"
    {
        format!("Profile ({})", humanize_profile_name(&st.active_profile))
    } else {
        "Profile".to_owned()
    }
}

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
    pub audio_channels: u8,
    #[serde(default)]
    pub audio_haptics_active: bool,
    #[serde(default)]
    pub audio_mode: String,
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
    let primary = if st.phase == "running" {
        if !st.audio_sink_ready || !st.audio_capture_alive {
            PrimaryState::Degraded
        } else if st.charging_state.as_deref() == Some("full") {
            PrimaryState::Charging {
                battery_pct: st.battery_percent,
                full: true,
            }
        } else if st.charging_state.as_deref() == Some("charging") {
            PrimaryState::Charging {
                battery_pct: st.battery_percent,
                full: false,
            }
        } else if let Some(p) = st.battery_percent.filter(|&p| p <= 20) {
            PrimaryState::LowBattery {
                battery_pct: p,
                critical: p <= 10,
            }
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

    IconVisualState { primary }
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

/// Strips parenthesized metadata and redundant vendor prefix (`"Flydigi APEX 6 Pro (k6)"` -> `"APEX 6 Pro"`).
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

/// Converts profile slugs into calm Title Case (`"action-shooter"` -> `"Action Shooter"`).
#[must_use]
pub fn humanize_profile_name(slug: &str) -> String {
    let mut parts = Vec::new();
    for word in slug.split(['-', '_']).filter(|w| !w.is_empty()) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            let mut out = String::new();
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
            parts.push(out);
        }
    }
    if parts.is_empty() {
        slug.to_owned()
    } else {
        parts.join(" ")
    }
}

/// Compact quiet version footer label (`sensed 0.2.2`), or clickable update notice when newer exists.
#[must_use]
pub fn format_footer_label(update_version: Option<&str>) -> String {
    update_version.map_or_else(
        || format!("sensed {APP_VERSION}"),
        |ver| format!("Update Available · {ver}"),
    )
}

#[cfg(test)]
#[must_use]
pub fn format_about_label() -> String {
    format_footer_label(None)
}

/// Formats the primary menu header (clean, calm, no icons or emojis).
#[must_use]
pub fn format_header(status: Option<&DaemonStatus>) -> String {
    match status {
        Some(st) if st.phase == "running" => short_model_name(&st.model).to_owned(),
        Some(st) if !st.unsupported_devices.is_empty() => "Unsupported Device".to_owned(),
        Some(_) => "No Controller".to_owned(),
        None => "sensed Off".to_owned(),
    }
}

/// Formats the secondary status line (always present for stable menu height).
#[must_use]
pub fn format_subtitle(status: Option<&DaemonStatus>) -> String {
    let Some(st) = status else {
        return "Service stopped".to_owned();
    };
    if st.phase == "running" {
        if !st.audio_sink_ready || !st.audio_capture_alive {
            return "Audio unavailable".to_owned();
        }
        let conn = if st.connection == "wired" {
            "Wired"
        } else {
            "Wireless"
        };
        let base = match (st.charging_state.as_deref(), st.battery_percent) {
            (Some("full"), _) => format!("{conn} · Full"),
            (Some("charging"), Some(p)) => format!("{conn} · Charging · {p}%"),
            (Some("charging"), None) => format!("{conn} · Charging"),
            (_, Some(p)) if p <= 20 => format!("{conn} · {p}% · Low"),
            (_, Some(p)) => format!("{conn} · {p}%"),
            (_, None) => conn.to_owned(),
        };
        return match st.audio_mode.as_str() {
            "hd_4ch" => format!("{base} · 4ch HD"),
            "hid_only" => format!("{base} · HID"),
            _ => base,
        };
    }
    if let Some(u) = st.unsupported_devices.first() {
        format!("{} ({}:{})", u.name, u.vid, u.pid)
    } else {
        "Waiting for connection".to_owned()
    }
}

/// Builds a concise 2-line tooltip `(title, body)` with zero emojis and honest affordances.
#[must_use]
pub fn format_tooltip(state: &PolledState) -> (String, String) {
    let st = state.status.as_ref();
    let title = if st.is_some() {
        format_header(st)
    } else {
        "sensed".to_owned()
    };
    let sub = format_subtitle(st);
    let body = match st {
        Some(s)
            if s.phase == "running"
                && s.audio_sink_ready
                && s.audio_capture_alive
                && !s.active_profile.is_empty()
                && s.active_profile != "default" =>
        {
            format!("{sub} · {}", humanize_profile_name(&s.active_profile))
        }
        _ => sub,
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
    fn derive_state_and_formatting_follow_apple_spec() {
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
        assert_eq!(format_subtitle(Some(&running)), "Wireless · 80%");
        assert_eq!(
            format_auto_profile_label(Some(&running)),
            "Auto (Action Shooter)"
        );
        assert_eq!(
            format_subtitle(Some(&DaemonStatus {
                audio_mode: "hd_4ch".to_owned(),
                audio_channels: 4,
                audio_haptics_active: true,
                ..running.clone()
            })),
            "Wireless · 80% · 4ch HD"
        );
        assert_eq!(
            format_subtitle(Some(&DaemonStatus {
                audio_mode: "hid_only".to_owned(),
                audio_channels: 4,
                ..running.clone()
            })),
            "Wireless · 80% · HID"
        );
        assert_eq!(humanize_profile_name("action-shooter"), "Action Shooter");
        assert_eq!(format_about_label(), format!("sensed {APP_VERSION}"));

        let (t, b) = format_tooltip(&PolledState {
            visual: derive_icon_state(Some(&running)),
            status: Some(running.clone()),
            profiles: vec![],
        });
        assert_eq!(t, "APEX 6 Pro");
        assert_eq!(b, "Wireless · 80% · Action Shooter");

        let degraded = DaemonStatus {
            audio_capture_alive: false,
            ..running.clone()
        };
        assert_eq!(
            derive_icon_state(Some(&degraded)).primary,
            PrimaryState::Degraded
        );
        assert_eq!(format_subtitle(Some(&degraded)), "Audio unavailable");

        let low = DaemonStatus {
            battery_percent: Some(18),
            ..running.clone()
        };
        assert_eq!(
            derive_icon_state(Some(&low)).primary,
            PrimaryState::LowBattery {
                battery_pct: 18,
                critical: false
            }
        );
        assert_eq!(format_subtitle(Some(&low)), "Wireless · 18% · Low");

        let crit = DaemonStatus {
            battery_percent: Some(8),
            ..running
        };
        assert_eq!(
            derive_icon_state(Some(&crit)).primary,
            PrimaryState::LowBattery {
                battery_pct: 8,
                critical: true
            }
        );

        assert_eq!(format_header(None), "sensed Off");
        assert_eq!(format_subtitle(None), "Service stopped");
        assert_eq!(
            format_header(Some(&DaemonStatus::default())),
            "No Controller"
        );
        assert_eq!(
            format_subtitle(Some(&DaemonStatus::default())),
            "Waiting for connection"
        );
    }
}
