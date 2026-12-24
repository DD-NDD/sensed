//! `sensed` — Windows `DualSense` bridge daemon and control CLI.
//!
//! Uses:
//! - USB/IP v1.1.1 composite virtual `DualSense` (`0x054C:0x0CE6`) via `usbip-win2`
//! - 4-channel 48 kHz USB Audio Class 1.0 haptics fed through [`PcmHapticsFeeder`]
//! - `WindowsHidTransport` (`SetupAPI` / `HidD_*` / overlapped I/O) on `0xFFA0`
//! - `WindowsXInputReader` for physical buttons, sticks, and triggers
//! - Named Pipe IPC (`\\.\pipe\sensed`) matching the Unix JSON status contract

#![allow(unsafe_code, clippy::too_many_lines)]

use clap::{Parser, Subcommand};
use sensed_audio::{AudioHealth, PcmHapticsFeeder};
use sensed_core::{
    ChargingState, ControllerDriver, DeviceCapabilities, HapticBlock2k, MotionProcessor,
    MotorFrame, PassthroughMotion,
};
use sensed_dsp::arbiter::DualPolicy;
use sensed_dsp::pipeline::{HapticsPipeline, PipelineConfig};
use sensed_hid::actor::{HidActorHandle, RgbActorConfig};
use sensed_hid::{
    Apex6Driver, HidCandidate, RgbState, WindowsHidTransport, WindowsXInputReader,
    discover_apex6_candidates, discover_unsupported_gamepads, select_candidate,
};
use sensed_profiles::{
    HapticsProfile, ProfileSource, ProfileStore, scan_proc_for_profile, validate_profile_slug,
};
use sensed_proto::dualsense::parse_output_report;
use sensed_proto::trigger_effects::{
    TriggerEffect, TriggerRenderer, TriggerTuning, decode_trigger_block,
};
use sensed_uhid::UhidEvent;
use sensed_uhid::VirtualDualSense;
use sensed_uhid::usbip::{
    USBIP_BUSID, USBIP_DEFAULT_PORT, UsbipBackend, attach_local_usbip, detach_local_usbip,
    find_usbip_exe,
};
use serde::Serialize;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};

const PIPE_NAME: &str = r"\\.\pipe\sensed";
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

struct TimerPeriodGuard;

impl TimerPeriodGuard {
    fn acquire() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

fn find_hidhide_cli() -> Option<PathBuf> {
    [
        r"C:\Program Files\Nefarius Software Solutions\HidHide\x64\HidHideCLI.exe",
        r"C:\Program Files\Nefarius Software Solutions\HidHide\HidHideCLI.exe",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.exists())
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    if matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
        if matches!(
            ctrl_type,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            for _ in 0..200 {
                if SHUTDOWN_DONE.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        1
    } else {
        0
    }
}

fn install_ctrl_handler() {
    // SAFETY: Handler only stores to an `AtomicBool`.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sensed",
    version,
    about = "Clean-room DualSense bridge for Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the background daemon (USB/IP virtual `DualSense`, HID actors, `XInput`, IPC).
    Daemon {
        /// Path to `config.toml` (built-in defaults used if missing).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional initial profile override.
        #[arg(long)]
        profile: Option<String>,
        /// TCP port for the local USB/IP v1.1.1 server.
        #[arg(long, default_value_t = USBIP_DEFAULT_PORT)]
        usbip_port: u16,
        /// Disable the composite 4ch USB Audio Class 1.0 haptics endpoint.
        #[arg(long)]
        no_audio: bool,
        /// Do not auto-invoke `usbip.exe attach`.
        #[arg(long)]
        no_attach: bool,
    },
    /// List attached compatible controllers.
    List,
    /// Check `usbip-win2`, `HidHide`, APEX 6 Pro HID, and `XInput` readiness.
    Diagnose,
    /// Query live daemon status over Named Pipe IPC.
    Status,
    /// Request the running daemon to stop cleanly.
    Stop,
    /// Manage active game profile overrides over IPC.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Adjust RGB write ceiling dynamically over IPC (`0` = unlimited).
    Rgb {
        /// Maximum RAM-4 writes per session (`0` = unlimited).
        #[arg(long)]
        max_writes: u64,
    },
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// List loaded profile slugs.
    List,
    /// Force a manual profile override.
    Set {
        /// Profile slug (e.g. `action-shooter`).
        slug: String,
    },
    /// Clear manual override and resume automatic detection.
    Clear,
    /// Hot-reload `config.toml` and `profiles/*.toml` without restarting.
    Reload,
}

#[derive(Debug, Clone, Serialize, Default)]
#[allow(clippy::struct_excessive_bools)]
struct CapabilitiesSnapshot {
    grip_haptics: bool,
    trigger_haptics: bool,
    imu: bool,
    rgb_lightbar: bool,
    battery: bool,
}

impl From<DeviceCapabilities> for CapabilitiesSnapshot {
    fn from(c: DeviceCapabilities) -> Self {
        Self {
            grip_haptics: c.grip_haptics,
            trigger_haptics: c.trigger_haptics,
            imu: c.imu,
            rgb_lightbar: c.rgb_lightbar,
            battery: c.battery,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct ActiveTuningSnapshot {
    dual_policy: String,
    pcm_scale: f64,
    rumble_scale: f64,
    weapon_snap_scale: f64,
    aim_feedback_scale: f64,
    deep_feedback_scale: f64,
    auto_gain: bool,
    soft_knee_limiter: bool,
    rms_target: f64,
    rumble_texture: bool,
    tune_dirty: bool,
}

impl From<&HapticsProfile> for ActiveTuningSnapshot {
    fn from(p: &HapticsProfile) -> Self {
        Self {
            dual_policy: p.dual_policy.clone(),
            pcm_scale: p.pcm_scale,
            rumble_scale: p.rumble_scale,
            weapon_snap_scale: p.weapon_snap_scale,
            aim_feedback_scale: p.aim_feedback_scale,
            deep_feedback_scale: p.deep_feedback_scale,
            auto_gain: p.auto_gain,
            soft_knee_limiter: p.soft_knee_limiter,
            rms_target: p.rms_target,
            rumble_texture: p.rumble_texture,
            tune_dirty: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct UnsupportedDeviceJson {
    vid: String,
    pid: String,
    name: String,
    hidraw_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct StatusSnapshot {
    schema: u32,
    phase: String,
    active_profile: String,
    profile_source: String,
    driver_id: String,
    model: String,
    connection: String,
    firmware_main: Option<u16>,
    battery_percent: Option<u8>,
    charging_state: Option<String>,
    capabilities: CapabilitiesSnapshot,
    motion_supported: bool,
    rgb_supported: bool,
    rgb_enabled: bool,
    rgb_state: String,
    rgb_writes: u64,
    auto_switch_enabled: bool,
    inputs: u64,
    outputs: u64,
    haptic_frames: u64,
    audio_sink_ready: bool,
    audio_capture_alive: bool,
    audio_channels: u8,
    audio_haptics_active: bool,
    audio_mode: String,
    waveform_overflow_drops: u64,
    waveform_stale_drops: u64,
    auto_pcm_gain: f64,
    limiter_gr_db: f64,
    write_retries: u64,
    dongle_wake_rearms: u64,
    active_tuning: ActiveTuningSnapshot,
    unsupported_devices: Vec<UnsupportedDeviceJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profiles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy)]
enum HapticsTestTarget {
    Grip,
    Trigger,
    All,
}

impl HapticsTestTarget {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "grip" => Some(Self::Grip),
            "trigger" => Some(Self::Trigger),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

struct ActiveTestPulse {
    target: HapticsTestTarget,
    started: Instant,
    duration: Duration,
}

impl ActiveTestPulse {
    fn sample(&self, now: Instant) -> Option<(u8, u8, [i8; 16], [i8; 16])> {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= self.duration {
            return None;
        }
        let grip = if matches!(
            self.target,
            HapticsTestTarget::Grip | HapticsTestTarget::All
        ) {
            110
        } else {
            0
        };
        let trig = if matches!(
            self.target,
            HapticsTestTarget::Trigger | HapticsTestTarget::All
        ) {
            [40_i8; 16]
        } else {
            [0_i8; 16]
        };
        Some((grip, grip, trig, trig))
    }
}

struct IpcState {
    manual: Option<String>,
    wrapper_pin: Option<(String, u32)>,
    max_rgb_override: Option<u64>,
    rgb_enabled_override: Option<bool>,
    auto_switch_override: Option<bool>,
    reload_pending: bool,
    battery_refresh_pending: bool,
    controller_connected: bool,
    last_test_at: Option<Instant>,
    last_snapshot: Option<StatusSnapshot>,
    last_status: String,
    profiles: Vec<String>,
    unsupported_devices: Vec<UnsupportedDeviceJson>,
}

impl IpcState {
    fn status_with_profiles_json(&self) -> String {
        if let Some(ref snap) = self.last_snapshot {
            let mut copy = snap.clone();
            copy.profiles = Some(self.profiles.iter().take(64).cloned().collect());
            copy.unsupported_devices
                .clone_from(&self.unsupported_devices);
            if let Ok(j) = serde_json::to_string(&copy) {
                return j;
            }
        }
        self.last_status.clone()
    }
}

fn pipe_name_wide() -> Vec<u16> {
    let mut w: Vec<u16> = PIPE_NAME.encode_utf16().collect();
    w.push(0);
    w
}

fn send_ipc(cmd: &str) -> io::Result<String> {
    let wide = pipe_name_wide();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let payload = format!("{cmd}\n");
    let mut written: u32 = 0;
    let ok = unsafe {
        WriteFile(
            handle,
            payload.as_ptr(),
            u32::try_from(payload.len()).unwrap_or(0),
            &raw mut written,
            null_mut(),
        )
    };
    let mut buf = vec![0_u8; 65_536];
    let mut read_n: u32 = 0;
    if ok != 0 {
        let _ = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                u32::try_from(buf.len()).unwrap_or(65_536),
                &raw mut read_n,
                null_mut(),
            )
        };
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf8_lossy(&buf[..read_n as usize])
        .trim()
        .to_owned())
}

fn dispatch_ipc(
    parts: &[&str],
    state: &Arc<Mutex<IpcState>>,
    test_tx: &SyncSender<HapticsTestTarget>,
) -> String {
    let mut st = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match parts {
        ["status.get"] => st.last_status.clone(),
        ["status.get", "--with-profiles"] => st.status_with_profiles_json(),
        ["profile.list"] => st.profiles.join(","),
        ["profile.set", slug] => {
            if !validate_profile_slug(slug) {
                return "err:invalid_slug".to_owned();
            }
            st.manual = Some((*slug).to_owned());
            format!("ok:manual={slug}")
        }
        ["profile.clear"] => {
            st.manual = None;
            "ok:cleared".to_owned()
        }
        ["profile.reload"] => {
            st.reload_pending = true;
            st.max_rgb_override = None;
            "ok:reloading".to_owned()
        }
        ["profile.pin", slug, pid] => {
            if !validate_profile_slug(slug) {
                return "err:invalid_slug".to_owned();
            }
            if let Ok(p) = pid.parse::<u32>() {
                st.wrapper_pin = Some(((*slug).to_owned(), p));
                format!("ok:pin={slug}:{p}")
            } else {
                "err:bad_pid".to_owned()
            }
        }
        ["profile.unpin", pid] => {
            if let Ok(p) = pid.parse::<u32>()
                && st.wrapper_pin.as_ref().is_some_and(|(_, cur)| *cur == p)
            {
                st.wrapper_pin = None;
            }
            "ok:unpinned".to_owned()
        }
        ["rgb.set_max", n] => {
            if let Ok(v) = n.parse::<u64>() {
                st.max_rgb_override = Some(v);
                format!("ok:rgb_max={v}")
            } else {
                "err:bad_number".to_owned()
            }
        }
        ["rgb.set_enabled", flag] => match *flag {
            "true" | "1" => {
                st.rgb_enabled_override = Some(true);
                "ok:rgb_enabled=true".to_owned()
            }
            "false" | "0" => {
                st.rgb_enabled_override = Some(false);
                "ok:rgb_enabled=false".to_owned()
            }
            _ => "err:invalid_bool".to_owned(),
        },
        ["autoswitch.set_enabled", flag] => match *flag {
            "true" | "1" => {
                st.auto_switch_override = Some(true);
                "ok:autoswitch=true".to_owned()
            }
            "false" | "0" => {
                st.auto_switch_override = Some(false);
                "ok:autoswitch=false".to_owned()
            }
            _ => "err:invalid_bool".to_owned(),
        },
        ["battery.refresh"] => {
            if !st.controller_connected {
                return "err:no_controller".to_owned();
            }
            st.battery_refresh_pending = true;
            "ok:battery_refresh".to_owned()
        }
        ["haptics.test", raw_target] => {
            if !st.controller_connected {
                return "err:no_controller".to_owned();
            }
            let Some(target) = HapticsTestTarget::parse(raw_target) else {
                return "err:invalid_target".to_owned();
            };
            let now = Instant::now();
            if st
                .last_test_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
            {
                return "err:cooldown".to_owned();
            }
            if test_tx.try_send(target).is_ok() {
                st.last_test_at = Some(now);
                format!("ok:test={raw_target}")
            } else {
                "err:busy".to_owned()
            }
        }
        ["daemon.stop"] => {
            SHUTDOWN_REQUESTED.store(true, Ordering::Release);
            "ok:stopping".to_owned()
        }
        ["diagnose.get"] => serde_json::json!({
            "platform": "windows",
            "usbip_found": find_usbip_exe().is_some(),
            "hidhide_present": find_hidhide_cli().is_some(),
            "hid_candidates": discover_apex6_candidates().len(),
        })
        .to_string(),
        _ => "err:unknown_command".to_owned(),
    }
}

fn spawn_pipe_server(
    ipc_state: Arc<Mutex<IpcState>>,
    test_tx: SyncSender<HapticsTestTarget>,
    stop: Arc<AtomicBool>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("sensed-ipc-win".to_owned())
        .spawn(move || {
            let wide = pipe_name_wide();
            while !stop.load(Ordering::Acquire) {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        wide.as_ptr(),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        4,
                        65_536,
                        4_096,
                        50,
                        null(),
                    )
                };
                if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0
                    || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                if connected && !stop.load(Ordering::Acquire) {
                    let mut buf = [0_u8; 1024];
                    let mut read_n: u32 = 0;
                    let ok = unsafe {
                        ReadFile(
                            pipe,
                            buf.as_mut_ptr(),
                            u32::try_from(buf.len()).unwrap_or(1024),
                            &raw mut read_n,
                            null_mut(),
                        )
                    };
                    if ok != 0 && read_n > 0 {
                        let line = String::from_utf8_lossy(&buf[..read_n as usize]);
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        let reply = format!("{}\n", dispatch_ipc(&parts, &ipc_state, &test_tx));
                        let mut written: u32 = 0;
                        let _ = unsafe {
                            WriteFile(
                                pipe,
                                reply.as_ptr(),
                                u32::try_from(reply.len()).unwrap_or(0),
                                &raw mut written,
                                null_mut(),
                            )
                        };
                    }
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe);
                    }
                }
                unsafe {
                    let _ = CloseHandle(pipe);
                }
            }
        })
}

fn default_config_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("sensed").join("config.toml");
    }
    PathBuf::from("config.toml")
}

fn rgb_backup_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("sensed").join("rgb-backup.bin");
    }
    std::env::temp_dir().join("sensed-rgb-backup.bin")
}

fn parse_policy(s: &str) -> DualPolicy {
    match s {
        "mix" => DualPolicy::Mix,
        "weighted_mix" => DualPolicy::WeightedMix,
        "firmware" => DualPolicy::Firmware,
        _ => DualPolicy::Priority,
    }
}

struct ConnectedController {
    driver_id: &'static str,
    model: String,
    connection: &'static str,
    firmware_main: Option<u16>,
    capabilities: DeviceCapabilities,
    actor: HidActorHandle,
}

fn try_connect_controller(
    store: &ProfileStore,
    previous: &mut Option<HidCandidate>,
) -> Option<ConnectedController> {
    let cands = discover_apex6_candidates();
    let chosen = select_candidate(&cands, previous.as_ref())?;
    let transport = WindowsHidTransport::open(&chosen.path).ok()?;
    let drv = Apex6Driver::probe(transport).ok()?;
    let info = drv.info().clone();
    let writer = drv.into_transport();
    let reader = writer.try_clone().ok()?;
    let rgb_cfg = RgbActorConfig {
        enabled: store.config.rgb.enabled,
        min_interval: Duration::from_millis(store.config.rgb.min_interval_ms.max(250)),
        color_tolerance: store.config.rgb.color_tolerance,
        max_writes: store.config.rgb.max_rgb_writes,
        backup_path: rgb_backup_path(),
    };
    let actor =
        HidActorHandle::spawn(reader, writer, rgb_cfg, info.battery, info.capabilities.imu).ok()?;
    tracing::info!(
        model = %info.model,
        connection = info.connection,
        "controller connected (Windows HID actors active)"
    );
    *previous = Some(chosen.clone());
    Some(ConnectedController {
        driver_id: info.driver_id,
        model: info.model,
        connection: info.connection,
        firmware_main: info.firmware_main,
        capabilities: info.capabilities,
        actor,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot(
    ctrl: Option<&ConnectedController>,
    active_slug: &str,
    source: ProfileSource,
    prof: &HapticsProfile,
    inputs: u64,
    outputs: u64,
    audio_health: &AudioHealth,
    ovf: u64,
    stale: u64,
    auto_pcm_gain: f64,
    limiter_gr_db: f64,
    rgb_enabled: bool,
    auto_switch_enabled: bool,
    last_pcm_haptics_at: Option<Instant>,
    last_hid_output_at: Option<Instant>,
) -> StatusSnapshot {
    let sink_ready = audio_health.sink_ready.load(Ordering::Acquire);
    let window = Duration::from_secs(2);
    let pcm_live = last_pcm_haptics_at.is_some_and(|t| t.elapsed() < window);
    let hid_live = last_hid_output_at.is_some_and(|t| t.elapsed() < window);
    let audio_channels = if sink_ready { 4 } else { 0 };
    let audio_mode = if pcm_live {
        "hd_4ch"
    } else if hid_live {
        "hid_only"
    } else if sink_ready {
        "idle"
    } else {
        "off"
    };
    let battery = ctrl.and_then(|c| c.actor.telemetry().battery());
    let charging_state = battery.map(|b| {
        match b.state {
            ChargingState::Discharging => "discharging",
            ChargingState::Charging => "charging",
            ChargingState::Full => "full",
        }
        .to_owned()
    });
    StatusSnapshot {
        schema: 1,
        phase: if ctrl.is_some() {
            "running".to_owned()
        } else {
            "waiting".to_owned()
        },
        active_profile: active_slug.to_owned(),
        profile_source: match source {
            ProfileSource::Default => "default",
            ProfileSource::AutoDetect => "auto",
            ProfileSource::WrapperPin => "wrapper_pin",
            ProfileSource::ManualOverride => "manual",
        }
        .to_owned(),
        driver_id: ctrl.map_or_else(String::new, |c| c.driver_id.to_owned()),
        model: ctrl.map_or_else(String::new, |c| c.model.clone()),
        connection: ctrl.map_or_else(String::new, |c| c.connection.to_owned()),
        firmware_main: ctrl.and_then(|c| c.firmware_main),
        battery_percent: battery.map(|b| b.percent),
        charging_state,
        capabilities: ctrl.map_or_else(CapabilitiesSnapshot::default, |c| c.capabilities.into()),
        motion_supported: ctrl.is_some_and(|c| c.capabilities.imu),
        rgb_supported: ctrl.is_some_and(|c| c.capabilities.rgb_lightbar),
        rgb_enabled,
        rgb_state: match ctrl.map(|c| c.actor.telemetry().rgb_state()) {
            Some(RgbState::Ready) => "ready",
            Some(RgbState::PausedAtLimit) => "paused_at_limit",
            Some(RgbState::Degraded) => "degraded",
            None => "unavailable",
        }
        .to_owned(),
        rgb_writes: ctrl.map_or(0, |c| {
            c.actor.telemetry().rgb_writes.load(Ordering::Acquire)
        }),
        auto_switch_enabled,
        inputs,
        outputs,
        haptic_frames: ctrl.map_or(0, |c| {
            c.actor.telemetry().haptic_frames.load(Ordering::Acquire)
        }),
        audio_sink_ready: sink_ready,
        audio_capture_alive: audio_health.capture_alive.load(Ordering::Acquire),
        audio_channels,
        audio_haptics_active: pcm_live,
        audio_mode: audio_mode.to_owned(),
        waveform_overflow_drops: ovf,
        waveform_stale_drops: stale,
        auto_pcm_gain,
        limiter_gr_db,
        write_retries: ctrl.map_or(0, |c| {
            c.actor.telemetry().write_retries.load(Ordering::Acquire)
        }),
        dongle_wake_rearms: ctrl.map_or(0, |c| {
            c.actor
                .telemetry()
                .dongle_wake_rearms
                .load(Ordering::Acquire)
        }),
        active_tuning: ActiveTuningSnapshot::from(prof),
        unsupported_devices: Vec::new(),
        profiles: None,
    }
}

fn run_daemon(
    config_path: &Path,
    initial_profile: Option<&str>,
    usbip_port: u16,
    no_audio: bool,
    no_attach: bool,
) -> io::Result<()> {
    install_ctrl_handler();
    SHUTDOWN_DONE.store(false, Ordering::Release);
    let _timer_guard = TimerPeriodGuard::acquire();
    let mut store = ProfileStore::load_from_path(config_path);
    let include_audio = store.config.audio.enabled && !no_audio;
    let audio_health = Arc::new(AudioHealth::default());
    audio_health
        .sink_ready
        .store(include_audio, Ordering::Release);

    let wave_queue: Arc<Mutex<VecDeque<(HapticBlock2k, Instant)>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(8)));
    let overflow_drops = Arc::new(AtomicU64::new(0));
    let stale_drops = Arc::new(AtomicU64::new(0));
    let feeder = Arc::new(Mutex::new(PcmHapticsFeeder::new()));

    let q_cb = Arc::clone(&wave_queue);
    let ovf_cb = Arc::clone(&overflow_drops);
    let health_cb = Arc::clone(&audio_health);
    let feeder_cb = Arc::clone(&feeder);
    let mac = [0x02, 0x53, 0x45, 0x4E, 0x53, 0x01];
    let usbip_backend = UsbipBackend::start(
        usbip_port,
        mac,
        include_audio,
        if include_audio {
            Some(Arc::new(move |pcm: &[u8]| {
                health_cb.capture_alive.store(true, Ordering::Release);
                let mut f = feeder_cb
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                f.push_pcm(pcm, |block| {
                    let mut q = q_cb
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if sensed_audio::feeder::push_haptic_block(&mut q, block, Instant::now()) {
                        ovf_cb.fetch_add(1, Ordering::Release);
                    }
                });
            }))
        } else {
            None
        },
    )?;
    let bound_port = usbip_backend.port();
    tracing::info!(
        port = bound_port,
        busid = USBIP_BUSID,
        include_audio,
        "USB/IP virtual DualSense server listening"
    );
    let mut attached_vhci_port: Option<u32> = None;
    let mut last_attach_try: Option<Instant> = None;
    if !no_attach {
        last_attach_try = Some(Instant::now());
        match attach_local_usbip(bound_port, USBIP_BUSID) {
            Ok(port) => {
                attached_vhci_port = port;
                tracing::info!(vhci_port = ?port, "attached virtual DualSense via usbip-win2");
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "auto usbip attach deferred; will retry (install usbip-win2 if missing)"
                );
            }
        }
    }
    let mut virtual_pad = VirtualDualSense::create(usbip_backend, mac)?;

    let (init_slug, init_prof, init_source) = store.resolve(initial_profile, None, None);
    let init_snap = build_snapshot(
        None,
        init_slug,
        init_source,
        init_prof,
        0,
        0,
        &audio_health,
        0,
        0,
        1.0,
        0.0,
        store.config.rgb.enabled,
        store.config.auto_switch.enabled,
        None,
        None,
    );
    let ipc_state = Arc::new(Mutex::new(IpcState {
        manual: initial_profile.map(str::to_owned),
        wrapper_pin: None,
        max_rgb_override: None,
        rgb_enabled_override: None,
        auto_switch_override: None,
        reload_pending: false,
        battery_refresh_pending: false,
        controller_connected: false,
        last_test_at: None,
        last_snapshot: Some(init_snap.clone()),
        last_status: serde_json::to_string(&init_snap).unwrap_or_else(|_| "{}".to_owned()),
        profiles: store.profiles.keys().cloned().collect(),
        unsupported_devices: Vec::new(),
    }));

    let worker_stop = Arc::new(AtomicBool::new(false));
    let (test_tx, test_rx) = mpsc::sync_channel::<HapticsTestTarget>(4);
    let ipc_worker = spawn_pipe_server(Arc::clone(&ipc_state), test_tx, Arc::clone(&worker_stop))?;

    let mut previous_candidate: Option<HidCandidate> = None;
    let mut ctrl: Option<ConnectedController> = None;
    let mut xinput = WindowsXInputReader::default();
    let mut motion_proc = PassthroughMotion;
    let mut pipeline = HapticsPipeline::new();
    let mut left_trig_renderer = TriggerRenderer::default();
    let mut right_trig_renderer = TriggerRenderer::default();
    let mut left_fx = TriggerEffect::Off;
    let mut right_fx = TriggerEffect::Off;
    let mut rumble_low = 0_u8;
    let mut rumble_high = 0_u8;
    let mut inputs_sent = 0_u64;
    let mut outputs_received = 0_u64;
    let mut active_test: Option<ActiveTestPulse> = None;
    let mut auto_match: Option<String> = None;
    let mut last_scan = Instant::now();
    let mut last_heartbeat = Instant::now();
    let mut last_bat_poll = Instant::now();
    let mut last_status_write = Instant::now();
    let mut last_pcm_haptics_at: Option<Instant> = None;
    let mut last_hid_output_at: Option<Instant> = None;
    let mut last_unsup_scan: Option<Instant> = None;
    let mut last_connect_try: Option<Instant> = None;
    let mut last_xinput_try: Option<Instant> = None;
    let mut next_tick = Instant::now();
    let mut pending_second: Option<(MotorFrame, Instant)> = None;

    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        if let Some(ref c) = ctrl
            && let Some((_, due)) = pending_second
            && Instant::now() >= due
            && let Some((f, _)) = pending_second.take()
        {
            c.actor.send_motor_frame(f);
        }

        let mut manual = None;
        let mut pin = None;
        let mut do_reload = false;
        let mut do_bat = false;
        let mut max_rgb_ovr = None;
        let mut rgb_enabled_ovr = None;
        let mut auto_switch_ovr = None;
        if let Ok(mut st) = ipc_state.try_lock() {
            do_reload = std::mem::take(&mut st.reload_pending);
            do_bat = std::mem::take(&mut st.battery_refresh_pending);
            manual.clone_from(&st.manual);
            pin = st.wrapper_pin.as_ref().map(|(s, _)| s.clone());
            max_rgb_ovr = st.max_rgb_override;
            rgb_enabled_ovr = st.rgb_enabled_override;
            auto_switch_ovr = st.auto_switch_override;
            st.controller_connected = ctrl.is_some();
        }
        if do_reload {
            store = ProfileStore::load_from_path(config_path);
            if let Ok(mut st) = ipc_state.lock() {
                st.profiles = store.profiles.keys().cloned().collect();
                st.max_rgb_override = None;
            }
            if let Some(ref c) = ctrl {
                c.actor
                    .telemetry()
                    .set_max_rgb_writes(store.config.rgb.max_rgb_writes);
            }
        }
        while let Ok(target) = test_rx.try_recv() {
            active_test = Some(ActiveTestPulse {
                target,
                started: Instant::now(),
                duration: Duration::from_millis(200),
            });
        }

        if !no_attach
            && !virtual_pad.backend().is_attached()
            && last_attach_try.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
        {
            last_attach_try = Some(Instant::now());
            match attach_local_usbip(bound_port, USBIP_BUSID) {
                Ok(port) => {
                    attached_vhci_port = port;
                    tracing::info!(vhci_port = ?port, "attached virtual DualSense via usbip-win2");
                }
                Err(e) => {
                    tracing::debug!(error = %e, "usbip attach retry deferred");
                }
            }
        }

        if ctrl.is_none()
            && last_connect_try.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            last_connect_try = Some(Instant::now());
            ctrl = try_connect_controller(&store, &mut previous_candidate);
        }
        if last_unsup_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            last_unsup_scan = Some(Instant::now());
            let unsup: Vec<UnsupportedDeviceJson> = discover_unsupported_gamepads(None)
                .into_iter()
                .map(|u| UnsupportedDeviceJson {
                    vid: format!("{:04x}", u.vid),
                    pid: format!("{:04x}", u.pid),
                    name: u.name,
                    hidraw_path: u.hidraw_path,
                })
                .collect();
            if let Ok(mut st) = ipc_state.try_lock() {
                st.unsupported_devices = unsup;
            }
        }

        let auto_switch_enabled = auto_switch_ovr.unwrap_or(store.config.auto_switch.enabled);
        let rgb_enabled = rgb_enabled_ovr.unwrap_or(store.config.rgb.enabled);
        if last_scan.elapsed()
            >= Duration::from_millis(store.config.auto_switch.scan_interval_ms.max(2000))
        {
            last_scan = Instant::now();
            auto_match = if auto_switch_enabled {
                scan_proc_for_profile(&store)
            } else {
                None
            };
        }

        let (active_slug, active_prof, source) =
            store.resolve(manual.as_deref(), pin.as_deref(), auto_match.as_deref());

        if let Some(ref c) = ctrl {
            c.actor.telemetry().set_rgb_enabled(rgb_enabled);
            if let Some(ovr) = max_rgb_ovr {
                c.actor.telemetry().set_max_rgb_writes(ovr);
            }
            if c.actor.telemetry().disconnected.load(Ordering::Acquire) {
                let dsp = pipeline.telemetry();
                tracing::info!(
                    ticks = dsp.ticks,
                    underrun_ticks = dsp.underrun_ticks,
                    avg_agc_gain = format_args!("{:.2}", dsp.avg_agc_gain()),
                    peak_gr_db = format_args!("{:.2}", dsp.peak_gr_db),
                    soft_knee_pct = format_args!("{:.2}", dsp.soft_knee_pct()),
                    "session DSP telemetry summary"
                );
                pipeline.reset_telemetry();
                tracing::warn!("controller disconnected; waiting for reconnect");
                pending_second = None;
                active_test = None;
                rumble_low = 0;
                rumble_high = 0;
                left_fx = TriggerEffect::Off;
                right_fx = TriggerEffect::Off;
                left_trig_renderer = TriggerRenderer::default();
                right_trig_renderer = TriggerRenderer::default();
                ctrl = None;
                last_connect_try = Some(Instant::now());
                continue;
            }
            if do_bat || last_bat_poll.elapsed() >= Duration::from_secs(15) {
                last_bat_poll = Instant::now();
                c.actor.request_battery_refresh();
            }
        }

        let changed = if xinput.is_connected()
            || ctrl.is_some()
            || last_xinput_try.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            if !xinput.is_connected() && ctrl.is_none() {
                last_xinput_try = Some(Instant::now());
            }
            xinput.poll().unwrap_or(false)
        } else {
            false
        };
        if changed && let Some(ref c) = ctrl {
            c.actor.notify_input_activity();
        }
        let mut input_state = *xinput.state();
        if let Some(ref c) = ctrl {
            input_state.battery = c.actor.telemetry().battery();
            if let Some(sample) = c.actor.telemetry().motion() {
                input_state.motion = motion_proc.process(sample);
            }
        }

        for _ in 0..32 {
            match virtual_pad.poll() {
                Ok(Some(UhidEvent::Output(raw))) => {
                    if let Some(out) = parse_output_report(&raw) {
                        outputs_received += 1;
                        if out.has_rumble() {
                            rumble_low = out.rumble_low;
                            rumble_high = out.rumble_high;
                            if rumble_low > 0 || rumble_high > 0 {
                                last_hid_output_at = Some(Instant::now());
                            }
                        }
                        if let Some(fx) = out.left_trigger {
                            left_fx = decode_trigger_block(&fx);
                            if !matches!(left_fx, TriggerEffect::Off) {
                                last_hid_output_at = Some(Instant::now());
                            }
                        }
                        if let Some(fx) = out.right_trigger {
                            right_fx = decode_trigger_block(&fx);
                            if !matches!(right_fx, TriggerEffect::Off) {
                                last_hid_output_at = Some(Instant::now());
                            }
                        }
                        if rgb_enabled
                            && let Some(color) = out.lightbar
                            && let Some(ref c) = ctrl
                        {
                            c.actor.set_lightbar(color);
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        if changed || last_heartbeat.elapsed() >= Duration::from_millis(4) {
            last_heartbeat = Instant::now();
            if virtual_pad.send_input_state(&input_state).is_ok() {
                inputs_sent += 1;
            }
        }

        let now = Instant::now();
        if next_tick <= now {
            next_tick += Duration::from_millis(8);
            if next_tick < now {
                next_tick = now + Duration::from_millis(8);
            }
            let block = {
                let mut q = wave_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (chosen, dropped) = sensed_audio::feeder::pop_haptic_block(&mut q, now);
                if dropped > 0 {
                    stale_drops.fetch_add(dropped, Ordering::Release);
                }
                chosen
            };
            if let Some(ref b) = block
                && (b.left.iter().any(|&s| s.abs() > 8) || b.right.iter().any(|&s| s.abs() > 8))
            {
                last_pcm_haptics_at = Some(now);
            }
            let t_tuning = TriggerTuning {
                aim_feedback_scale: active_prof.aim_feedback_scale,
                deep_feedback_scale: active_prof.deep_feedback_scale,
                weapon_snap_scale: active_prof.weapon_snap_scale,
            };
            let (mut lt_samples, lt_burst) =
                left_trig_renderer.render(left_fx, input_state.l2, t_tuning);
            let (mut rt_samples, rt_burst) =
                right_trig_renderer.render(right_fx, input_state.r2, t_tuning);
            let mut eff_low = rumble_low;
            let mut eff_high = rumble_high;
            if let Some(ref pulse) = active_test {
                if let Some((gl, gr, tlt, trt)) = pulse.sample(now) {
                    eff_low = eff_low.max(gl);
                    eff_high = eff_high.max(gr);
                    if tlt.iter().any(|&s| s != 0) {
                        lt_samples = tlt;
                    }
                    if trt.iter().any(|&s| s != 0) {
                        rt_samples = trt;
                    }
                } else {
                    active_test = None;
                }
            }
            let p_cfg = PipelineConfig {
                pcm_scale: active_prof.pcm_scale,
                rumble_scale: active_prof.rumble_scale,
                mix_rumble_with_pcm: active_prof.mix_rumble_with_pcm,
                grip_trigger_duck: active_prof.grip_trigger_duck,
                soft_knee_limiter: active_prof.soft_knee_limiter,
                dual_policy: parse_policy(&active_prof.dual_policy),
                agc: sensed_dsp::limiter::AgcConfig {
                    enabled: active_prof.auto_gain,
                    min_gain: active_prof.auto_gain_min,
                    max_gain: active_prof.auto_gain_max,
                    target_ratio: active_prof.auto_gain_target_ratio,
                    rms_target: active_prof.rms_target,
                },
                shaper: sensed_dsp::shaper::ShaperConfig {
                    enabled: active_prof.rumble_texture,
                    gamma: active_prof.rumble_gamma,
                    hold_ms: active_prof.rumble_texture_hold_ms,
                },
                eq: sensed_dsp::eq::EqConfig {
                    enabled: active_prof.vcm_eq_enabled,
                    freq_hz: active_prof.vcm_eq_freq_hz,
                    gain_db: active_prof.vcm_eq_gain_db,
                    q: active_prof.vcm_eq_q,
                },
            };
            let res = pipeline.render_pair(
                &p_cfg,
                block.as_ref(),
                eff_low,
                eff_high,
                lt_samples,
                rt_samples,
                lt_burst,
                rt_burst,
            );
            if let Some(ref c) = ctrl {
                if let Some((overdue, _)) = pending_second.take() {
                    c.actor.send_motor_frame(overdue);
                }
                pending_second = Some((res.second_half, now + Duration::from_millis(4)));
                c.actor.send_motor_frame(res.first_half);
            }

            if last_status_write.elapsed() >= Duration::from_secs(1) {
                last_status_write = now;
                if include_audio {
                    audio_health
                        .capture_alive
                        .store(virtual_pad.backend().is_attached(), Ordering::Release);
                }
                let mut snap = build_snapshot(
                    ctrl.as_ref(),
                    active_slug,
                    source,
                    active_prof,
                    inputs_sent,
                    outputs_received,
                    &audio_health,
                    overflow_drops.load(Ordering::Acquire),
                    stale_drops.load(Ordering::Acquire),
                    res.auto_pcm_gain,
                    res.limiter_gr_db,
                    rgb_enabled,
                    auto_switch_enabled,
                    last_pcm_haptics_at,
                    last_hid_output_at,
                );
                if let Ok(mut st) = ipc_state.try_lock() {
                    snap.unsupported_devices.clone_from(&st.unsupported_devices);
                    if let Ok(j) = serde_json::to_string(&snap) {
                        st.last_status = j;
                    }
                    st.last_snapshot = Some(snap.clone());
                }
                if let Some(ref p) = store.config.general.status_json_path {
                    if let Some(parent) = p.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Ok(j) = serde_json::to_string(&snap) {
                        let tmp = p.with_extension("json.tmp");
                        if fs::write(&tmp, j).is_ok() {
                            let _ = fs::rename(&tmp, p);
                        }
                    }
                }
            }
        }
        if ctrl.is_none() && !virtual_pad.backend().is_attached() {
            thread::sleep(Duration::from_millis(50));
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }

    let dsp = pipeline.telemetry();
    if dsp.ticks > 0 {
        tracing::info!(
            ticks = dsp.ticks,
            underrun_ticks = dsp.underrun_ticks,
            avg_agc_gain = format_args!("{:.2}", dsp.avg_agc_gain()),
            peak_gr_db = format_args!("{:.2}", dsp.peak_gr_db),
            soft_knee_pct = format_args!("{:.2}", dsp.soft_knee_pct()),
            "final DSP telemetry summary"
        );
    }
    worker_stop.store(true, Ordering::Release);
    // Wake blocking ConnectNamedPipe with a dummy client connect.
    let _ = send_ipc("status.get");
    let _ = ipc_worker.join();
    if let Some(port) = attached_vhci_port {
        let _ = detach_local_usbip(port);
    }
    drop(ctrl);
    drop(virtual_pad);
    SHUTDOWN_DONE.store(true, Ordering::Release);
    Ok(())
}

fn run_diagnose() {
    let usbip = find_usbip_exe();
    let hidhide = find_hidhide_cli().is_some();
    let cands = discover_apex6_candidates();
    let mut xi = WindowsXInputReader::default();
    let _ = xi.poll();
    println!("platform=windows");
    println!(
        "usbip_exe={}",
        usbip.as_ref().map_or("MISSING (install usbip-win2)", |p| p
            .to_str()
            .unwrap_or("found"))
    );
    println!("hidhide_present={hidhide}");
    println!("hid_candidates={}", cands.len());
    println!("xinput_connected={}", xi.is_connected());
}

pub fn main() -> io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Daemon {
            config,
            profile,
            usbip_port,
            no_audio,
            no_attach,
        } => {
            let path = config.unwrap_or_else(default_config_path);
            run_daemon(&path, profile.as_deref(), usbip_port, no_audio, no_attach)
        }
        Commands::List => {
            let cands = discover_apex6_candidates();
            if cands.is_empty() {
                println!("No compatible Flydigi APEX 6 Pro interfaces found.");
            } else {
                for c in cands {
                    println!(
                        "hid  {:04x}:{:04x}  if={}  {}",
                        c.vendor_id,
                        c.product_id,
                        c.interface_number,
                        c.path.display()
                    );
                }
            }
            Ok(())
        }
        Commands::Diagnose => {
            run_diagnose();
            Ok(())
        }
        Commands::Status => {
            println!("{}", send_ipc("status.get")?);
            Ok(())
        }
        Commands::Stop => {
            println!("{}", send_ipc("daemon.stop")?);
            Ok(())
        }
        Commands::Profile { action } => {
            let msg = match action {
                ProfileAction::List => "profile.list".to_owned(),
                ProfileAction::Set { slug } => format!("profile.set {slug}"),
                ProfileAction::Clear => "profile.clear".to_owned(),
                ProfileAction::Reload => "profile.reload".to_owned(),
            };
            println!("{}", send_ipc(&msg)?);
            Ok(())
        }
        Commands::Rgb { max_writes } => {
            println!("{}", send_ipc(&format!("rgb.set_max {max_writes}"))?);
            Ok(())
        }
    }
}
