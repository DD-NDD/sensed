//! Lightweight zero-dependency GitHub Releases update checker for `sensed-tray`.
//!
//! Runs silently on a background thread (15 s after launch, then every 24 h)
//! and never modifies binaries on disk.

use crate::ipc::APP_VERSION;
use serde::Deserialize;
use std::process::Command;
use std::time::Duration;

const RELEASES_API_URL: &str = "https://api.github.com/repos/DD-NDD/sensed/releases/latest";
const RELEASES_URL_PREFIX: &str = "https://github.com/DD-NDD/sensed/releases/";
const FALLBACK_RELEASE_URL: &str = "https://github.com/DD-NDD/sensed/releases/latest";

/// Delay before the first background update check after tray launch.
pub const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(15);
/// Interval between subsequent background update checks.
pub const CHECK_INTERVAL: Duration = Duration::from_hours(24);

/// Verified newer release metadata returned by the background checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Clean version string without leading `'v'` (e.g. `"0.2.3"`).
    pub version: String,
    /// Validated GitHub Releases HTML URL.
    pub url: String,
}

#[derive(Debug, Deserialize)]
struct ReleasePayload {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Parses a strict `major.minor.patch` `SemVer` string (accepting an optional `'v'` prefix).
#[must_use]
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` iff `candidate` parses cleanly and is strictly newer than `current`.
#[must_use]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Extracts a verified [`UpdateInfo`] from a GitHub Releases API JSON response.
#[must_use]
pub fn parse_update_response(current_version: &str, json: &str) -> Option<UpdateInfo> {
    let payload: ReleasePayload = serde_json::from_str(json).ok()?;
    if payload.draft || payload.prerelease {
        return None;
    }
    let clean_ver = payload
        .tag_name
        .trim()
        .strip_prefix('v')
        .unwrap_or(payload.tag_name.trim());
    if !is_newer_version(current_version, clean_ver) {
        return None;
    }
    let url = if payload.html_url.starts_with(RELEASES_URL_PREFIX) {
        payload.html_url
    } else {
        FALLBACK_RELEASE_URL.to_owned()
    };
    Some(UpdateInfo {
        version: clean_ver.to_owned(),
        url,
    })
}

/// Checks GitHub Releases once synchronously; returns `None` on offline/error/up-to-date.
#[must_use]
pub fn check_latest_release() -> Option<UpdateInfo> {
    let body = fetch_latest_json()?;
    parse_update_response(APP_VERSION, &body)
}

#[cfg(unix)]
fn fetch_latest_json() -> Option<String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: sensed-tray",
            RELEASES_API_URL,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[cfg(windows)]
fn fetch_latest_json() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         Invoke-RestMethod -Uri '{RELEASES_API_URL}' -Headers @{{'User-Agent'='sensed-tray';'Accept'='application/vnd.github+json'}} -TimeoutSec 8 | ConvertTo-Json -Compress"
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Opens a validated GitHub Releases URL in the user's default browser.
pub fn open_release_page(url: &str) {
    let safe_url = if url.starts_with(RELEASES_URL_PREFIX) {
        url.to_owned()
    } else {
        FALLBACK_RELEASE_URL.to_owned()
    };
    let _ = std::thread::Builder::new()
        .name("sensed-tray-open-url".to_owned())
        .spawn(move || {
            #[cfg(unix)]
            {
                let _ = Command::new("xdg-open").arg(&safe_url).status();
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let _ = Command::new("rundll32.exe")
                    .args(["url.dll,FileProtocolHandler", &safe_url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.2.3"), Some((0, 2, 3)));
        assert_eq!(parse_semver("1.10.2"), Some((1, 10, 2)));
        assert_eq!(parse_semver("0.2.3-rc1"), None);
        assert_eq!(parse_semver("0.2"), None);
        assert!(is_newer_version("0.2.2", "v0.2.3"));
        assert!(is_newer_version("0.2.2", "0.10.0"));
        assert!(!is_newer_version("0.2.2", "0.2.2"));
        assert!(!is_newer_version("0.2.2", "0.2.1"));
    }

    #[test]
    fn parse_update_response_validates_flags_and_url_prefix() {
        let newer = r#"{"tag_name":"v0.2.3","html_url":"https://github.com/DD-NDD/sensed/releases/tag/v0.2.3","draft":false,"prerelease":false}"#;
        assert_eq!(
            parse_update_response("0.2.2", newer),
            Some(UpdateInfo {
                version: "0.2.3".to_owned(),
                url: "https://github.com/DD-NDD/sensed/releases/tag/v0.2.3".to_owned(),
            })
        );

        let evil_url = r#"{"tag_name":"v0.2.3","html_url":"https://evil.example/payload","draft":false,"prerelease":false}"#;
        assert_eq!(
            parse_update_response("0.2.2", evil_url).map(|u| u.url),
            Some(FALLBACK_RELEASE_URL.to_owned())
        );

        let pre = r#"{"tag_name":"v0.3.0","html_url":"https://github.com/DD-NDD/sensed/releases/tag/v0.3.0","draft":false,"prerelease":true}"#;
        assert_eq!(parse_update_response("0.2.2", pre), None);

        let same = r#"{"tag_name":"v0.2.2","html_url":"https://github.com/DD-NDD/sensed/releases/tag/v0.2.2","draft":false,"prerelease":false}"#;
        assert_eq!(parse_update_response("0.2.2", same), None);
    }
}
