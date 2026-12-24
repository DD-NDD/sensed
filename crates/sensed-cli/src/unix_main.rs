//! `sensed` — clean-room `DualSense` bridge daemon and control CLI (Unix).

use clap::{Parser, Subcommand};
use sensed_audio::{AudioEndpoint, probe_pulse_library};
use sensed_core::{
    ChargingState, ControllerDriver, DeviceCapabilities, HapticBlock2k, MotionProcessor,
    MotorFrame, PassthroughMotion,
};
use sensed_dsp::arbiter::DualPolicy;
use sensed_dsp::pipeline::{HapticsPipeline, PipelineConfig};
use sensed_hid::actor::{HidActorHandle, RgbActorConfig};
use sensed_hid::evdev::{LinuxEvdevInput, discover_apex6_evdev};
use sensed_hid::{
    Apex6Driver, LinuxHidTransport, RgbState, UnsupportedDevice, discover_apex6_candidates,
    discover_unsupported_gamepads, select_candidate,
};
use sensed_profiles::{
    HapticsProfile, ProfileSource, ProfileStore, save_profile_to_disk, scan_proc_for_profile,
    toml_mini::tune_haptics_kv, validate_profile_slug,
};
use sensed_proto::dualsense::{DualSenseInputState, parse_output_report};
use sensed_proto::trigger_effects::{
    TriggerEffect, TriggerRenderer, TriggerTuning, decode_trigger_block,
};
use sensed_uhid::usbip::{
    USBIP_BUSID, USBIP_DEFAULT_PORT, UsbipBackend, attach_local_usbip, detach_local_usbip,
    find_usbip_exe,
};
use sensed_uhid::{LinuxUhidBackend, UhidEvent, VirtualDualSense};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

extern "C" fn handle_reload_signal(_sig: libc::c_int) {
    RELOAD_REQUESTED.store(true, Ordering::Release);
}

#[allow(unsafe_code)]
fn install_signal_handlers() {
    // SAFETY: Signal handlers only perform lock-free atomic flag stores.
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            handle_reload_signal as *const () as libc::sighandler_t,
        );
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sensed",
    version,
    about = "Clean-room DualSense bridge for Linux"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the background daemon (virtual sink, UHID, evdev, HID actors, IPC worker).
    Daemon {
        /// Path to `config.toml` (built-in defaults used if missing).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional initial profile override.
        #[arg(long)]
        profile: Option<String>,
        /// Skip exclusive `EVIOCGRAB` on the physical gamepad (diagnostics only).
        #[arg(long)]
        no_grab: bool,
        /// Expose a single composite USB `DualSense` (HID + 4ch UAC1) via Linux `vhci-hcd` USB/IP.
        #[arg(long)]
        usbip: bool,
        /// Localhost TCP port used when `--usbip` is enabled.
        #[arg(long, default_value_t = USBIP_DEFAULT_PORT)]
        usbip_port: u16,
    },
    /// List attached compatible controllers and evdev nodes.
    List,
    /// Check `/dev/uhid`, `hid-playstation`, `libpulse-simple`, and device permissions.
    Diagnose,
    /// Query live daemon status over IPC.
    Status,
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
    /// Measure VCM grip resonance via IMU sweep and diagnose recent DSP telemetry.
    Calibrate {
        /// Skip hardware sweep and only analyze recent `journalctl` DSP telemetry.
        #[arg(long)]
        diagnose_only: bool,
        /// Duration per frequency band in milliseconds.
        #[arg(long, default_value_t = 450)]
        band_ms: u64,
        /// Sine drive amplitude (`16..=80` out of `127`).
        #[arg(long, default_value_t = 56)]
        amp: u8,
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
    grip_trigger_duck: f64,
    rms_target: f64,
    auto_gain: bool,
    rumble_texture: bool,
    soft_knee_limiter: bool,
    tune_dirty: bool,
}

impl ActiveTuningSnapshot {
    fn from_profile(prof: &HapticsProfile, tune_dirty: bool) -> Self {
        Self {
            dual_policy: prof.dual_policy.clone(),
            pcm_scale: prof.pcm_scale,
            rumble_scale: prof.rumble_scale,
            weapon_snap_scale: prof.weapon_snap_scale,
            aim_feedback_scale: prof.aim_feedback_scale,
            deep_feedback_scale: prof.deep_feedback_scale,
            grip_trigger_duck: prof.grip_trigger_duck,
            rms_target: prof.rms_target,
            auto_gain: prof.auto_gain,
            rumble_texture: prof.rumble_texture,
            soft_knee_limiter: prof.soft_knee_limiter,
            tune_dirty,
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

impl From<&UnsupportedDevice> for UnsupportedDeviceJson {
    fn from(d: &UnsupportedDevice) -> Self {
        Self {
            vid: format!("{:04X}", d.vid),
            pid: format!("{:04X}", d.pid),
            name: d.name.clone(),
            hidraw_path: d.hidraw_path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct StatusSnapshot {
    schema: u8,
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

#[derive(Debug, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct DiagnoseReport {
    uhid_present: bool,
    hid_playstation_present: bool,
    libpulse_simple_loaded: bool,
    pactl_available: bool,
    udev_access_ok: bool,
    hidraw_candidates: Vec<String>,
    evdev_candidates: Vec<String>,
    unsupported_devices: Vec<UnsupportedDeviceJson>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HapticsTestTarget {
    Grip,
    TriggerL,
    TriggerR,
    All,
}

impl HapticsTestTarget {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "grip" => Some(Self::Grip),
            "trigger_l" => Some(Self::TriggerL),
            "trigger_r" => Some(Self::TriggerR),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

struct ActiveTestPulse {
    target: HapticsTestTarget,
    started: Instant,
    duration: Duration,
    scale: f64,
}

impl ActiveTestPulse {
    fn sample_if_active(&self, now: Instant) -> Option<(u8, u8, [i8; 16], [i8; 16])> {
        let elapsed = now.duration_since(self.started);
        if elapsed >= self.duration {
            return None;
        }
        let grip = if matches!(
            self.target,
            HapticsTestTarget::Grip | HapticsTestTarget::All
        ) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                (170.0 * self.scale).round().clamp(0.0, 220.0) as u8
            }
        } else {
            0
        };
        let mut lt = [0_i8; 16];
        let mut rt = [0_i8; 16];
        // Safe trigger test clamp: |sample| <= 48 on -128..=127.
        #[allow(clippy::cast_possible_truncation)]
        let trig_amp = (48.0 * self.scale).round().clamp(0.0, 48.0) as i8;
        let trig_l = matches!(
            self.target,
            HapticsTestTarget::TriggerL | HapticsTestTarget::All
        );
        let trig_r = matches!(
            self.target,
            HapticsTestTarget::TriggerR | HapticsTestTarget::All
        );
        let base_t = elapsed.as_secs_f64();
        for i in 0_u8..16 {
            let phase = 2.0 * std::f64::consts::PI * 120.0 * (base_t + f64::from(i) * 0.0005);
            #[allow(clippy::cast_possible_truncation)]
            let s = (phase.sin() * f64::from(trig_amp))
                .round()
                .clamp(-48.0, 48.0) as i8;
            let idx = usize::from(i);
            if trig_l {
                lt[idx] = s;
            }
            if trig_r {
                rt[idx] = s;
            }
        }
        Some((grip, grip, lt, rt))
    }
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("sensed").join("config.toml");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home)
        .join(".config")
        .join("sensed")
        .join("config.toml")
}

fn ipc_socket_path_from(xdg_runtime_dir: Option<&str>) -> PathBuf {
    if let Some(rt) = xdg_runtime_dir
        && !rt.is_empty()
    {
        return PathBuf::from(rt).join("sensed").join("control.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/sensed-{uid}")).join("control.sock")
}

fn ipc_socket_path() -> PathBuf {
    ipc_socket_path_from(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
}

fn rgb_backup_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg)
            .join("sensed")
            .join("apex6_led_backup.bin");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("sensed")
        .join("apex6_led_backup.bin")
}

fn send_ipc(cmd: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(ipc_socket_path())?;
    let timeout = Some(Duration::from_millis(800));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    stream.write_all(cmd.as_bytes())?;
    stream.write_all(b"\n")?;
    let mut reader = BufReader::new(stream).take(65_536);
    let mut reply = String::new();
    let _ = reader.read_line(&mut reply)?;
    Ok(reply.trim().to_owned())
}

fn parse_policy(name: &str) -> DualPolicy {
    match name {
        "mix" => DualPolicy::Mix,
        "weighted_mix" => DualPolicy::WeightedMix,
        "firmware" => DualPolicy::Firmware,
        _ => DualPolicy::Priority,
    }
}

fn write_status_atomic(path: &Path, snapshot: &StatusSnapshot) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(snapshot) {
        let tmp = path.with_extension("json.tmp");
        if let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
        {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            if file.write_all(json.as_bytes()).is_ok() && file.flush().is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

fn build_diagnose_report(bound_container: Option<&str>) -> DiagnoseReport {
    let uhid = Path::new("/dev/uhid");
    let uhid_present = uhid.exists();
    let udev_access_ok = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(uhid)
        .is_ok();
    let hid_playstation_present = Path::new("/sys/bus/hid/drivers/playstation").exists();
    let libpulse_simple_loaded = probe_pulse_library();
    let pactl_available = Command::new("pactl")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let hidraw_candidates = discover_apex6_candidates()
        .into_iter()
        .take(16)
        .map(|c| c.path.display().to_string())
        .collect();
    let evdev_candidates = discover_apex6_evdev()
        .into_iter()
        .take(16)
        .map(|e| format!("{} ({})", e.path.display(), e.name))
        .collect();
    let unsupported_devices = discover_unsupported_gamepads(bound_container)
        .iter()
        .map(UnsupportedDeviceJson::from)
        .collect();
    DiagnoseReport {
        uhid_present,
        hid_playstation_present,
        libpulse_simple_loaded,
        pactl_available,
        udev_access_ok,
        hidraw_candidates,
        evdev_candidates,
        unsupported_devices,
    }
}

/// Debounces `/proc` auto-switch matches using `enter_ms` and `exit_ms` hysteresis.
#[derive(Debug, Default)]
struct SwitchDebouncer {
    active: Option<String>,
    pending: Option<(String, Instant)>,
    missing_since: Option<Instant>,
}

impl SwitchDebouncer {
    fn update(
        &mut self,
        candidate: Option<String>,
        now: Instant,
        enter_ms: u64,
        exit_ms: u64,
    ) -> Option<String> {
        let enter_dur = Duration::from_millis(enter_ms);
        let exit_dur = Duration::from_millis(exit_ms);
        match candidate {
            Some(ref slug) if self.active.as_deref() == Some(slug.as_str()) => {
                self.pending = None;
                self.missing_since = None;
            }
            Some(slug) => {
                self.missing_since = None;
                if let Some((ref cur, started)) = self.pending
                    && cur == &slug
                {
                    if now.duration_since(started) >= enter_dur {
                        self.active = Some(slug);
                        self.pending = None;
                    }
                } else if enter_dur.is_zero() {
                    self.active = Some(slug);
                    self.pending = None;
                } else {
                    self.pending = Some((slug, now));
                }
            }
            None => {
                self.pending = None;
                if self.active.is_some() {
                    if let Some(started) = self.missing_since {
                        if now.duration_since(started) >= exit_dur {
                            self.active = None;
                            self.missing_since = None;
                        }
                    } else if exit_dur.is_zero() {
                        self.active = None;
                    } else {
                        self.missing_since = Some(now);
                    }
                }
            }
        }
        self.active.clone()
    }
}

#[allow(clippy::struct_excessive_bools)]
struct IpcState {
    manual: Option<String>,
    wrapper_pin: Option<(String, u32)>,
    max_rgb_override: Option<u64>,
    rgb_enabled_override: Option<bool>,
    auto_switch_override: Option<bool>,
    reload_pending: bool,
    battery_refresh_pending: bool,
    controller_connected: bool,
    bound_container: Option<String>,
    last_battery_refresh_at: Option<Instant>,
    last_test_at: Option<Instant>,
    last_game_active_at: Option<Instant>,
    last_snapshot: Option<StatusSnapshot>,
    last_status: String,
    profiles: Vec<String>,
    tuned_profiles: HashMap<String, HapticsProfile>,
    tune_dirty: bool,
    unsupported_devices: Vec<UnsupportedDeviceJson>,
    config_path: PathBuf,
}

impl IpcState {
    fn prune_dead_pin(&mut self) {
        if let Some((_, pid)) = self.wrapper_pin
            && !Path::new(&format!("/proc/{pid}")).exists()
        {
            self.wrapper_pin = None;
        }
    }

    fn status_with_profiles_json(&self) -> String {
        if let Some(ref snap) = self.last_snapshot {
            let mut copy = snap.clone();
            copy.profiles = Some(self.profiles.iter().take(64).cloned().collect());
            copy.unsupported_devices
                .clone_from(&self.unsupported_devices);
            copy.active_tuning.tune_dirty = self.tune_dirty;
            if let Ok(j) = serde_json::to_string(&copy) {
                return j;
            }
        }
        self.last_status.clone()
    }
}

fn handle_ipc_client(
    stream: UnixStream,
    state: &Arc<Mutex<IpcState>>,
    test_tx: Option<&SyncSender<HapticsTestTarget>>,
) {
    let _ = stream.set_nonblocking(false);
    let timeout = Some(Duration::from_millis(50));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream).take(1024);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    let reply = dispatch_ipc_command(&parts, state, test_tx);
    let _ = writeln!(write_stream, "{reply}");
}

#[allow(clippy::too_many_lines)]
fn dispatch_ipc_command(
    parts: &[&str],
    state: &Arc<Mutex<IpcState>>,
    test_tx: Option<&SyncSender<HapticsTestTarget>>,
) -> String {
    match parts {
        ["diagnose.get"] => {
            let bound = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .bound_container
                .clone();
            let report = build_diagnose_report(bound.as_deref());
            serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_owned())
        }
        ["profile.save", slug] => {
            if !validate_profile_slug(slug) {
                return "err:invalid_slug".to_owned();
            }
            let (cfg_path, prof_to_save) = {
                let st = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(prof) = st.tuned_profiles.get(*slug).cloned() else {
                    return "err:unknown_profile".to_owned();
                };
                (st.config_path.clone(), prof)
            };
            match save_profile_to_disk(&cfg_path, slug, &prof_to_save) {
                Ok(_) => {
                    let mut st = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.tune_dirty = false;
                    if !st.profiles.iter().any(|p| p == *slug) {
                        st.profiles.push((*slug).to_owned());
                        st.profiles.sort();
                    }
                    format!("ok:saved={slug}")
                }
                Err(e) => format!("err:save_failed:{e}"),
            }
        }
        _ => {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.prune_dead_pin();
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
                    st.tune_dirty = false;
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
                ["profile.tune", slug, kv] => {
                    if !validate_profile_slug(slug) {
                        return "err:invalid_slug".to_owned();
                    }
                    let Some((key, val)) = kv.split_once('=') else {
                        return "err:bad_kv".to_owned();
                    };
                    let prof = st.tuned_profiles.entry((*slug).to_owned()).or_default();
                    match tune_haptics_kv(prof, key.trim(), val.trim()) {
                        Ok(()) => {
                            st.tune_dirty = true;
                            format!("ok:tuned={slug}:{key}")
                        }
                        Err(code) => format!("err:{code}"),
                    }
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
                    let now = Instant::now();
                    if st
                        .last_battery_refresh_at
                        .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2))
                    {
                        return "err:cooldown".to_owned();
                    }
                    st.last_battery_refresh_at = Some(now);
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
                    if st
                        .last_game_active_at
                        .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2))
                    {
                        return "err:game_active".to_owned();
                    }
                    if let Some(tx) = test_tx
                        && tx.try_send(target).is_ok()
                    {
                        st.last_test_at = Some(now);
                        format!("ok:test={raw_target}")
                    } else {
                        "err:busy".to_owned()
                    }
                }
                _ => "err:unknown_command".to_owned(),
            }
        }
    }
}

/// Schedules the second 4 ms `MotorFrame` half without blocking the 8 ms main loop.
#[derive(Debug, Default)]
struct MotorHalfScheduler {
    pending_second_half: Option<(MotorFrame, Instant)>,
}

impl MotorHalfScheduler {
    fn take_if_due(&mut self, now: Instant) -> Option<MotorFrame> {
        if let Some((_, due)) = self.pending_second_half
            && now >= due
        {
            return self.pending_second_half.take().map(|(frame, _)| frame);
        }
        None
    }

    fn schedule_second_half(&mut self, frame: MotorFrame, now: Instant) -> Option<MotorFrame> {
        let overdue = self.pending_second_half.take().map(|(prev, _)| prev);
        self.pending_second_half = Some((frame, now + Duration::from_millis(4)));
        overdue
    }

    fn sleep_duration(&self, now: Instant) -> Duration {
        let max_sleep = Duration::from_millis(1);
        match self.pending_second_half {
            Some((_, due)) => due.saturating_duration_since(now).min(max_sleep),
            None => max_sleep,
        }
    }

    fn clear(&mut self) {
        self.pending_second_half = None;
    }
}

struct ConnectedController {
    driver_id: &'static str,
    model: String,
    connection: &'static str,
    firmware_main: Option<u16>,
    capabilities: DeviceCapabilities,
    container_id: String,
    actor: HidActorHandle,
}

fn try_connect_controller(
    store: &ProfileStore,
    previous: &mut Option<sensed_hid::HidCandidate>,
) -> Option<ConnectedController> {
    let cands = discover_apex6_candidates();
    let chosen = select_candidate(&cands, previous.as_ref())?;
    let transport = LinuxHidTransport::open(&chosen.path).ok()?;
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
        imu = info.capabilities.imu,
        "controller connected (dual HID actors active)"
    );
    *previous = Some(chosen.clone());
    Some(ConnectedController {
        driver_id: info.driver_id,
        model: info.model,
        connection: info.connection,
        firmware_main: info.firmware_main,
        capabilities: info.capabilities,
        container_id: chosen.container_id.clone(),
        actor,
    })
}

fn build_pipeline_config(prof: &HapticsProfile) -> PipelineConfig {
    PipelineConfig {
        pcm_scale: prof.pcm_scale,
        rumble_scale: prof.rumble_scale,
        mix_rumble_with_pcm: prof.mix_rumble_with_pcm,
        grip_trigger_duck: prof.grip_trigger_duck,
        soft_knee_limiter: prof.soft_knee_limiter,
        dual_policy: parse_policy(&prof.dual_policy),
        agc: sensed_dsp::limiter::AgcConfig {
            enabled: prof.auto_gain,
            min_gain: prof.auto_gain_min,
            max_gain: prof.auto_gain_max,
            target_ratio: prof.auto_gain_target_ratio,
            rms_target: prof.rms_target,
        },
        shaper: sensed_dsp::shaper::ShaperConfig {
            enabled: prof.rumble_texture,
            gamma: prof.rumble_gamma,
            hold_ms: prof.rumble_texture_hold_ms,
        },
        eq: sensed_dsp::eq::EqConfig {
            enabled: prof.vcm_eq_enabled,
            freq_hz: prof.vcm_eq_freq_hz,
            gain_db: prof.vcm_eq_gain_db,
            q: prof.vcm_eq_q,
        },
    }
}

#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct SnapshotMetrics<'a> {
    ctrl: Option<&'a ConnectedController>,
    active_slug: &'a str,
    source: ProfileSource,
    prof: &'a HapticsProfile,
    inputs_sent: u64,
    outputs_received: u64,
    audio_sink_ready: bool,
    audio_capture_alive: bool,
    overflow_drops: u64,
    stale_drops: u64,
    auto_pcm_gain: f64,
    limiter_gr_db: f64,
    rgb_enabled: bool,
    auto_switch_enabled: bool,
    tune_dirty: bool,
    last_pcm_haptics_at: Option<Instant>,
    last_hid_output_at: Option<Instant>,
}

fn classify_audio_mode(
    sink_ready: bool,
    last_pcm_haptics_at: Option<Instant>,
    last_hid_output_at: Option<Instant>,
) -> (u8, bool, &'static str) {
    let window = Duration::from_secs(2);
    let pcm_live = last_pcm_haptics_at.is_some_and(|t| t.elapsed() < window);
    let hid_live = last_hid_output_at.is_some_and(|t| t.elapsed() < window);
    let channels = if sink_ready { 4 } else { 0 };
    let mode = if pcm_live {
        "hd_4ch"
    } else if hid_live {
        "hid_only"
    } else if sink_ready {
        "idle"
    } else {
        "off"
    };
    (channels, pcm_live, mode)
}

fn build_status_snapshot(m: SnapshotMetrics<'_>) -> StatusSnapshot {
    let battery = m.ctrl.and_then(|c| c.actor.telemetry().battery());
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
        phase: if m.ctrl.is_some() {
            "running".to_owned()
        } else {
            "waiting".to_owned()
        },
        active_profile: m.active_slug.to_owned(),
        profile_source: match m.source {
            ProfileSource::Default => "default",
            ProfileSource::AutoDetect => "auto",
            ProfileSource::WrapperPin => "wrapper_pin",
            ProfileSource::ManualOverride => "manual",
        }
        .to_owned(),
        driver_id: m.ctrl.map_or_else(String::new, |c| c.driver_id.to_owned()),
        model: m.ctrl.map_or_else(String::new, |c| c.model.clone()),
        connection: m.ctrl.map_or_else(String::new, |c| c.connection.to_owned()),
        firmware_main: m.ctrl.and_then(|c| c.firmware_main),
        battery_percent: battery.map(|b| b.percent),
        charging_state,
        capabilities: m
            .ctrl
            .map_or_else(CapabilitiesSnapshot::default, |c| c.capabilities.into()),
        motion_supported: m.ctrl.is_some_and(|c| c.capabilities.imu),
        rgb_supported: m.ctrl.is_some_and(|c| c.capabilities.rgb_lightbar),
        rgb_enabled: m.rgb_enabled,
        rgb_state: match m.ctrl.map(|c| c.actor.telemetry().rgb_state()) {
            Some(RgbState::Ready) => "ready",
            Some(RgbState::PausedAtLimit) => "paused_at_limit",
            Some(RgbState::Degraded) => "degraded",
            None => "unavailable",
        }
        .to_owned(),
        rgb_writes: m.ctrl.map_or(0, |c| {
            c.actor.telemetry().rgb_writes.load(Ordering::Acquire)
        }),
        auto_switch_enabled: m.auto_switch_enabled,
        inputs: m.inputs_sent,
        outputs: m.outputs_received,
        haptic_frames: m.ctrl.map_or(0, |c| {
            c.actor.telemetry().haptic_frames.load(Ordering::Acquire)
        }),
        audio_sink_ready: m.audio_sink_ready,
        audio_capture_alive: m.audio_capture_alive,
        audio_channels: classify_audio_mode(
            m.audio_sink_ready,
            m.last_pcm_haptics_at,
            m.last_hid_output_at,
        )
        .0,
        audio_haptics_active: classify_audio_mode(
            m.audio_sink_ready,
            m.last_pcm_haptics_at,
            m.last_hid_output_at,
        )
        .1,
        audio_mode: classify_audio_mode(
            m.audio_sink_ready,
            m.last_pcm_haptics_at,
            m.last_hid_output_at,
        )
        .2
        .to_owned(),
        waveform_overflow_drops: m.overflow_drops,
        waveform_stale_drops: m.stale_drops,
        auto_pcm_gain: m.auto_pcm_gain,
        limiter_gr_db: m.limiter_gr_db,
        write_retries: m.ctrl.map_or(0, |c| {
            c.actor.telemetry().write_retries.load(Ordering::Acquire)
        }),
        dongle_wake_rearms: m.ctrl.map_or(0, |c| {
            c.actor
                .telemetry()
                .dongle_wake_rearms
                .load(Ordering::Acquire)
        }),
        active_tuning: ActiveTuningSnapshot::from_profile(m.prof, m.tune_dirty),
        unsupported_devices: Vec::new(),
        profiles: None,
    }
}

fn spawn_ipc_worker(
    listener: UnixListener,
    ipc_state: Arc<Mutex<IpcState>>,
    test_tx: SyncSender<HapticsTestTarget>,
    stop: Arc<AtomicBool>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("sensed-ipc".to_owned())
        .spawn(move || {
            let mut last_unsupported_scan: Option<Instant> = None;
            while !stop.load(Ordering::Acquire) {
                for _ in 0..8 {
                    match listener.accept() {
                        Ok((stream, _)) => handle_ipc_client(stream, &ipc_state, Some(&test_tx)),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                if last_unsupported_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(4)) {
                    last_unsupported_scan = Some(Instant::now());
                    let bound = ipc_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .bound_container
                        .clone();
                    let found: Vec<UnsupportedDeviceJson> =
                        discover_unsupported_gamepads(bound.as_deref())
                            .iter()
                            .map(UnsupportedDeviceJson::from)
                            .collect();
                    let mut st = ipc_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.unsupported_devices = found;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
}

#[derive(Clone)]
struct CachedControl {
    manual: Option<String>,
    pin: Option<String>,
    max_rgb_ovr: Option<u64>,
    rgb_enabled_ovr: Option<bool>,
    auto_switch_ovr: Option<bool>,
    tune_dirty: bool,
}

enum PadBackend {
    Uhid(VirtualDualSense<LinuxUhidBackend>),
    Usbip(VirtualDualSense<UsbipBackend>),
}

impl PadBackend {
    fn poll(&mut self) -> io::Result<Option<UhidEvent>> {
        match self {
            Self::Uhid(p) => p.poll(),
            Self::Usbip(p) => p.poll(),
        }
    }

    fn send_input_state(&mut self, state: &DualSenseInputState) -> io::Result<()> {
        match self {
            Self::Uhid(p) => p.send_input_state(state),
            Self::Usbip(p) => p.send_input_state(state),
        }
    }

    fn usbip_attached(&self) -> bool {
        match self {
            Self::Uhid(_) => false,
            Self::Usbip(p) => p.backend().is_attached(),
        }
    }
}

fn acquire_instance_lock(sock_path: &Path) -> io::Result<fs::File> {
    let lock_path = sock_path.with_extension("sock.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
        |_| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Another sensed daemon is already running (stop it first before launching a new instance).",
            )
        },
    )?;
    Ok(file)
}

#[allow(clippy::too_many_lines)]
fn run_daemon(
    config_path: &Path,
    initial_profile: Option<String>,
    no_grab: bool,
    use_usbip: bool,
    usbip_port: u16,
) -> io::Result<()> {
    sensed_audio::init_pulse_env();
    install_signal_handlers();
    if let Some(one) = NonZeroU64::new(1) {
        let _ = rustix::thread::set_current_timer_slack(Some(one));
    }
    let mut store = ProfileStore::load_from_path(config_path);
    let sock_path = ipc_socket_path();
    if let Some(parent) = sock_path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let _instance_lock = acquire_instance_lock(&sock_path)?;
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let wave_queue: Arc<Mutex<VecDeque<(HapticBlock2k, Instant)>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(8)));
    let overflow_drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stale_drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let include_audio = store.config.audio.enabled;
    let audio = if !use_usbip && include_audio {
        let q = Arc::clone(&wave_queue);
        let ovf = Arc::clone(&overflow_drops);
        let wd = Duration::from_millis(store.config.audio.watchdog_interval_ms.max(500));
        match AudioEndpoint::start(&store.config.audio.sink_name, wd, move |block| {
            let mut guard = q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if sensed_audio::feeder::push_haptic_block(&mut guard, block, Instant::now()) {
                ovf.fetch_add(1, Ordering::Release);
            }
        }) {
            Ok(ep) => {
                tracing::info!(sink = %ep.sink_name(), "4-channel virtual haptics sink ready");
                Some(ep)
            }
            Err(e) => {
                tracing::warn!(error = %e, "virtual audio haptics unavailable; continuing without PCM");
                None
            }
        }
    } else {
        None
    };

    let mut attached_vhci_port: Option<u32> = None;
    let mut virtual_pad_init: Option<PadBackend> = None;
    let mut usbip_capture_alive = false;
    if use_usbip {
        let q_cb = Arc::clone(&wave_queue);
        let ovf_cb = Arc::clone(&overflow_drops);
        let feeder = Arc::new(Mutex::new(sensed_audio::feeder::PcmHapticsFeeder::new()));
        let mac = [0x02, 0x53, 0x45, 0x4E, 0x53, 0x01];
        let sink_cb = if include_audio {
            Some(Arc::new(move |pcm: &[u8]| {
                let mut f = feeder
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
            }) as Arc<dyn Fn(&[u8]) + Send + Sync>)
        } else {
            None
        };
        let backend = UsbipBackend::start(usbip_port, mac, include_audio, sink_cb)?;
        let port = backend.port();
        tracing::info!(
            port,
            include_audio,
            "USB/IP composite DualSense server listening on 127.0.0.1"
        );
        if find_usbip_exe().is_some() {
            match attach_local_usbip(port, USBIP_BUSID) {
                Ok(p) => {
                    attached_vhci_port = p;
                    tracing::info!(vhci_port = ?p, "attached composite DualSense via Linux vhci-hcd");
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "auto usbip attach failed (try: sudo modprobe vhci-hcd && sudo usbip attach -r 127.0.0.1 -b {})",
                        USBIP_BUSID
                    );
                }
            }
        } else {
            tracing::warn!(
                "usbip CLI not found (install via `sudo dnf install -y usbip`, then `sudo modprobe vhci-hcd && sudo usbip attach -r 127.0.0.1 -b {}`)",
                USBIP_BUSID
            );
        }
        virtual_pad_init = Some(PadBackend::Usbip(VirtualDualSense::create(backend, mac)?));
    }

    let (init_slug, init_prof, init_source) = store.resolve(initial_profile.as_deref(), None, None);
    let init_snapshot = build_status_snapshot(SnapshotMetrics {
        ctrl: None,
        active_slug: init_slug,
        source: init_source,
        prof: init_prof,
        inputs_sent: 0,
        outputs_received: 0,
        audio_sink_ready: if use_usbip {
            include_audio
        } else {
            audio
                .as_ref()
                .is_some_and(|a| a.health.sink_ready.load(Ordering::Acquire))
        },
        audio_capture_alive: if use_usbip {
            usbip_capture_alive
        } else {
            audio
                .as_ref()
                .is_some_and(|a| a.health.capture_alive.load(Ordering::Acquire))
        },
        overflow_drops: 0,
        stale_drops: 0,
        auto_pcm_gain: 1.0,
        limiter_gr_db: 0.0,
        rgb_enabled: store.config.rgb.enabled,
        auto_switch_enabled: store.config.auto_switch.enabled,
        tune_dirty: false,
        last_pcm_haptics_at: None,
        last_hid_output_at: None,
    });
    let init_status_json =
        serde_json::to_string(&init_snapshot).unwrap_or_else(|_| "{}".to_owned());
    if let Some(ref p) = store.config.general.status_json_path {
        write_status_atomic(p, &init_snapshot);
    }

    let tuned_profiles: HashMap<String, HapticsProfile> = store
        .profiles
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let ipc_state = Arc::new(Mutex::new(IpcState {
        manual: initial_profile.clone(),
        wrapper_pin: None,
        max_rgb_override: None,
        rgb_enabled_override: None,
        auto_switch_override: None,
        reload_pending: false,
        battery_refresh_pending: false,
        controller_connected: false,
        bound_container: None,
        last_battery_refresh_at: None,
        last_test_at: None,
        last_game_active_at: None,
        last_snapshot: Some(init_snapshot),
        last_status: init_status_json,
        profiles: store.profiles.keys().cloned().collect(),
        tuned_profiles,
        tune_dirty: false,
        unsupported_devices: Vec::new(),
        config_path: config_path.to_path_buf(),
    }));

    let worker_stop = Arc::new(AtomicBool::new(false));
    let (test_tx, test_rx) = mpsc::sync_channel::<HapticsTestTarget>(4);
    let ipc_worker = spawn_ipc_worker(
        listener,
        Arc::clone(&ipc_state),
        test_tx,
        Arc::clone(&worker_stop),
    )?;

    let mut cached = CachedControl {
        manual: initial_profile,
        pin: None,
        max_rgb_ovr: None,
        rgb_enabled_ovr: None,
        auto_switch_ovr: None,
        tune_dirty: false,
    };
    let mut active_test: Option<ActiveTestPulse> = None;
    let mut last_game_active_at: Option<Instant> = None;
    let mut last_pcm_haptics_at: Option<Instant> = None;
    let mut last_hid_output_at: Option<Instant> = None;
    let mut previous_candidate = None;
    let mut ctrl: Option<ConnectedController> = None;
    let mut virtual_pad: Option<PadBackend> = virtual_pad_init;
    let mut evdev: Option<LinuxEvdevInput> = None;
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
    let mut debouncer = SwitchDebouncer::default();
    let mut auto_match: Option<String> = None;
    let mut last_scan = Instant::now();
    let mut last_heartbeat = Instant::now();
    let mut last_battery_poll = Instant::now();
    let mut last_status_write = Instant::now();
    let mut last_connect_try: Option<Instant> = None;
    let mut last_evdev_try: Option<Instant> = None;
    let mut last_pin_prune = Instant::now();
    let mut next_tick = Instant::now();
    let mut motor_sched = MotorHalfScheduler::default();

    tracing::info!(grab_evdev = !no_grab, "sensed daemon running");
    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        if let Some(ref c) = ctrl
            && let Some(frame) = motor_sched.take_if_due(Instant::now())
        {
            c.actor.send_motor_frame(frame);
        }

        // Non-blocking control snapshot refresh via try_lock so 4 ms pacing never stalls.
        let mut do_reload = RELOAD_REQUESTED.swap(false, Ordering::AcqRel);
        let mut do_bat_refresh = false;
        if let Ok(mut st) = ipc_state.try_lock() {
            if last_pin_prune.elapsed() >= Duration::from_secs(1) {
                last_pin_prune = Instant::now();
                st.prune_dead_pin();
            }
            do_reload |= std::mem::take(&mut st.reload_pending);
            do_bat_refresh = std::mem::take(&mut st.battery_refresh_pending);
            cached.manual.clone_from(&st.manual);
            cached.pin = st.wrapper_pin.as_ref().map(|(s, _)| s.clone());
            cached.max_rgb_ovr = st.max_rgb_override;
            cached.rgb_enabled_ovr = st.rgb_enabled_override;
            cached.auto_switch_ovr = st.auto_switch_override;
            cached.tune_dirty = st.tune_dirty;
            st.controller_connected = ctrl.is_some();
            st.bound_container = ctrl.as_ref().map(|c| c.container_id.clone());
            st.last_game_active_at = last_game_active_at;
        }

        if do_reload {
            store = ProfileStore::load_from_path(config_path);
            cached.max_rgb_ovr = None;
            if let Ok(mut st) = ipc_state.lock() {
                st.profiles = store.profiles.keys().cloned().collect();
                st.tuned_profiles = store
                    .profiles
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                st.max_rgb_override = None;
                st.tune_dirty = false;
            }
            if let Some(ref c) = ctrl {
                c.actor
                    .telemetry()
                    .set_max_rgb_writes(store.config.rgb.max_rgb_writes);
            }
            tracing::info!(count = store.profiles.len(), "reloaded config and profiles");
        }

        while let Ok(target) = test_rx.try_recv() {
            active_test = Some(ActiveTestPulse {
                target,
                started: Instant::now(),
                duration: Duration::from_millis(200),
                scale: 1.0,
            });
        }

        if ctrl.is_none()
            && last_connect_try.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            last_connect_try = Some(Instant::now());
            if let Some(connected) = try_connect_controller(&store, &mut previous_candidate) {
                ctrl = Some(connected);
                last_evdev_try = None;
                if !use_usbip
                    && virtual_pad.is_none()
                    && let Ok(uhid) = LinuxUhidBackend::open()
                    && let Ok(pad) =
                        VirtualDualSense::create(uhid, [0x02, 0x53, 0x45, 0x4E, 0x53, 0x01])
                {
                    virtual_pad = Some(PadBackend::Uhid(pad));
                }
            }
        }

        if ctrl.is_some()
            && evdev.is_none()
            && last_evdev_try.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            last_evdev_try = Some(Instant::now());
            if let Some(cand) = discover_apex6_evdev().into_iter().next() {
                match LinuxEvdevInput::open(&cand.path, !no_grab) {
                    Ok(reader) => {
                        tracing::info!(path = %cand.path.display(), grabbed = !no_grab, "attached physical gamepad evdev");
                        evdev = Some(reader);
                    }
                    Err(e) => {
                        tracing::debug!(path = %cand.path.display(), error = %e, "evdev open/grab deferred");
                    }
                }
            }
        }

        let auto_switch_enabled = cached
            .auto_switch_ovr
            .unwrap_or(store.config.auto_switch.enabled);
        let rgb_enabled = cached.rgb_enabled_ovr.unwrap_or(store.config.rgb.enabled);

        if last_scan.elapsed()
            >= Duration::from_millis(store.config.auto_switch.scan_interval_ms.max(250))
        {
            last_scan = Instant::now();
            let raw = if auto_switch_enabled {
                scan_proc_for_profile(&store)
            } else {
                None
            };
            auto_match = debouncer.update(
                raw,
                last_scan,
                store.config.auto_switch.enter_debounce_ms,
                store.config.auto_switch.exit_debounce_ms,
            );
        }

        let (active_slug, base_prof, source) = store.resolve(
            cached.manual.as_deref(),
            cached.pin.as_deref(),
            auto_match.as_deref(),
        );
        let tuned_opt = ipc_state
            .try_lock()
            .ok()
            .and_then(|st| st.tuned_profiles.get(active_slug).cloned());
        let active_prof = tuned_opt.as_ref().unwrap_or(base_prof);

        if let Some(ref c) = ctrl {
            c.actor.telemetry().set_rgb_enabled(rgb_enabled);
            if let Some(ovr) = cached.max_rgb_ovr {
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
                tracing::warn!("controller disconnected; releasing evdev and waiting");
                active_test = None;
                motor_sched.clear();
                rumble_low = 0;
                rumble_high = 0;
                left_fx = TriggerEffect::Off;
                right_fx = TriggerEffect::Off;
                left_trig_renderer = TriggerRenderer::default();
                right_trig_renderer = TriggerRenderer::default();
                evdev = None;
                ctrl = None;
                last_connect_try = Some(Instant::now());
                continue;
            }
            if do_bat_refresh || last_battery_poll.elapsed() >= Duration::from_secs(15) {
                last_battery_poll = Instant::now();
                c.actor.request_battery_refresh();
            }
        }

        let mut evdev_changed = false;
        if let Some(ref mut inp) = evdev {
            match inp.poll() {
                Ok(changed) => evdev_changed = changed,
                Err(e) => {
                    tracing::warn!(error = %e, "evdev disconnected; re-scanning");
                    evdev = None;
                }
            }
        }
        if evdev_changed && let Some(ref c) = ctrl {
            c.actor.notify_input_activity();
        }

        let mut input_state = evdev
            .as_ref()
            .map_or_else(DualSenseInputState::default, |inp| *inp.state());
        if let Some(ref c) = ctrl {
            input_state.battery = c.actor.telemetry().battery();
            if let Some(sample) = c.actor.telemetry().motion() {
                input_state.motion = motion_proc.process(sample);
            }
        }

        if let Some(pad) = virtual_pad.as_mut() {
            for _ in 0..32 {
                match pad.poll() {
                    Ok(Some(UhidEvent::Output(raw))) => {
                        if let Some(out) = parse_output_report(&raw) {
                            outputs_received += 1;
                            if out.has_rumble() {
                                let prev_low = rumble_low;
                                let prev_high = rumble_high;
                                rumble_low = out.rumble_low;
                                rumble_high = out.rumble_high;
                                if (rumble_low > 0) != (prev_low > 0)
                                    || (rumble_high > 0) != (prev_high > 0)
                                    || rumble_low.abs_diff(prev_low) >= 24
                                    || rumble_high.abs_diff(prev_high) >= 24
                                {
                                    tracing::debug!(
                                        low = rumble_low,
                                        high = rumble_high,
                                        "dualsense rumble update"
                                    );
                                }
                                if rumble_low > 0 || rumble_high > 0 {
                                    let now_hid = Instant::now();
                                    last_game_active_at = Some(now_hid);
                                    last_hid_output_at = Some(now_hid);
                                }
                            }
                            if let Some(fx) = out.left_trigger {
                                let decoded = decode_trigger_block(&fx);
                                if decoded != left_fx {
                                    tracing::debug!(
                                        side = "L2",
                                        opcode = fx[0],
                                        raw = ?fx,
                                        effect = ?decoded,
                                        "dualsense trigger effect changed"
                                    );
                                }
                                left_fx = decoded;
                                if !matches!(left_fx, TriggerEffect::Off) {
                                    let now_hid = Instant::now();
                                    last_game_active_at = Some(now_hid);
                                    last_hid_output_at = Some(now_hid);
                                }
                            }
                            if let Some(fx) = out.right_trigger {
                                let decoded = decode_trigger_block(&fx);
                                if decoded != right_fx {
                                    tracing::debug!(
                                        side = "R2",
                                        opcode = fx[0],
                                        raw = ?fx,
                                        effect = ?decoded,
                                        "dualsense trigger effect changed"
                                    );
                                }
                                right_fx = decoded;
                                if !matches!(right_fx, TriggerEffect::Off) {
                                    let now_hid = Instant::now();
                                    last_game_active_at = Some(now_hid);
                                    last_hid_output_at = Some(now_hid);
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
            if evdev_changed || last_heartbeat.elapsed() >= Duration::from_millis(4) {
                last_heartbeat = Instant::now();
                if pad.send_input_state(&input_state).is_ok() {
                    inputs_sent += 1;
                }
            }
        }

        if let Some(ref c) = ctrl
            && let Some(frame) = motor_sched.take_if_due(Instant::now())
        {
            c.actor.send_motor_frame(frame);
        }

        if next_tick <= Instant::now() {
            let now = Instant::now();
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
                last_game_active_at = Some(now);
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
                if let Some((gl, gr, tlt, trt)) = pulse.sample_if_active(now) {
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

            let p_cfg = build_pipeline_config(active_prof);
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
                if let Some(overdue) = motor_sched.schedule_second_half(res.second_half, now) {
                    c.actor.send_motor_frame(overdue);
                }
                c.actor.send_motor_frame(res.first_half);
            }

            if last_status_write.elapsed() >= Duration::from_secs(1) {
                last_status_write = Instant::now();
                if use_usbip {
                    usbip_capture_alive =
                        virtual_pad.as_ref().is_some_and(PadBackend::usbip_attached);
                }
                let mut snapshot = build_status_snapshot(SnapshotMetrics {
                    ctrl: ctrl.as_ref(),
                    active_slug,
                    source,
                    prof: active_prof,
                    inputs_sent,
                    outputs_received,
                    audio_sink_ready: if use_usbip {
                        include_audio
                    } else {
                        audio
                            .as_ref()
                            .is_some_and(|a| a.health.sink_ready.load(Ordering::Acquire))
                    },
                    audio_capture_alive: if use_usbip {
                        usbip_capture_alive
                    } else {
                        audio
                            .as_ref()
                            .is_some_and(|a| a.health.capture_alive.load(Ordering::Acquire))
                    },
                    overflow_drops: overflow_drops.load(Ordering::Acquire),
                    stale_drops: stale_drops.load(Ordering::Acquire),
                    auto_pcm_gain: res.auto_pcm_gain,
                    limiter_gr_db: res.limiter_gr_db,
                    rgb_enabled,
                    auto_switch_enabled,
                    tune_dirty: cached.tune_dirty,
                    last_pcm_haptics_at,
                    last_hid_output_at,
                });
                if let Ok(mut st) = ipc_state.try_lock() {
                    snapshot
                        .unsupported_devices
                        .clone_from(&st.unsupported_devices);
                    if let Ok(json) = serde_json::to_string(&snapshot) {
                        st.last_status = json;
                    }
                    st.last_snapshot = Some(snapshot.clone());
                }
                if let Some(ref p) = store.config.general.status_json_path {
                    write_status_atomic(p, &snapshot);
                }
            }
        }
        let sleep_for = if ctrl.is_none() && virtual_pad.is_none() {
            Duration::from_millis(50)
        } else {
            motor_sched.sleep_duration(Instant::now())
        };
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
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
    tracing::info!("sensed daemon shutting down cleanly");
    worker_stop.store(true, Ordering::Release);
    let _ = ipc_worker.join();
    drop(evdev);
    drop(ctrl);
    if let Some(port) = attached_vhci_port {
        let _ = detach_local_usbip(port);
    }
    drop(virtual_pad);
    drop(audio);
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

fn run_diagnose() {
    let report = build_diagnose_report(None);
    println!("uhid_present={}", report.uhid_present);
    println!("hid_playstation_present={}", report.hid_playstation_present);
    println!("libpulse_simple_loaded={}", report.libpulse_simple_loaded);
    println!("pactl_available={}", report.pactl_available);
    println!("udev_access_ok={}", report.udev_access_ok);
    println!("hidraw_candidates={}", report.hidraw_candidates.len());
    println!("evdev_candidates={}", report.evdev_candidates.len());
    for e in report.evdev_candidates {
        println!("  evdev={e}");
    }
    if !report.unsupported_devices.is_empty() {
        println!("unsupported_devices={}", report.unsupported_devices.len());
        for u in report.unsupported_devices {
            println!(
                "  unsupported={}:{} \"{}\" ({})",
                u.vid, u.pid, u.name, u.hidraw_path
            );
        }
    }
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
            no_grab,
            usbip,
            usbip_port,
        } => {
            let path = config.unwrap_or_else(default_config_path);
            run_daemon(&path, profile, no_grab, usbip, usbip_port)
        }
        Commands::List => {
            let cands = discover_apex6_candidates();
            let evdevs = discover_apex6_evdev();
            if cands.is_empty() && evdevs.is_empty() {
                println!("No compatible Flydigi APEX 6 Pro interfaces found.");
            } else {
                for c in cands {
                    println!(
                        "hidraw {}  {:04x}:{:04x}  if={}  container={}",
                        c.path.display(),
                        c.vendor_id,
                        c.product_id,
                        c.interface_number,
                        c.container_id
                    );
                }
                for e in evdevs {
                    println!(
                        "evdev  {}  {:04x}:{:04x}  name=\"{}\"",
                        e.path.display(),
                        e.vendor_id,
                        e.product_id,
                        e.name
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
        Commands::Calibrate {
            diagnose_only,
            band_ms,
            amp,
        } => {
            if !diagnose_only {
                run_vcm_sweep(band_ms.clamp(200, 1200), f64::from(amp.clamp(16, 80)))?;
                println!();
            }
            diagnose_dsp_telemetry();
            Ok(())
        }
    }
}

fn measure_imu_band(
    tx: &mut LinuxHidTransport,
    freq_hz: Option<f64>,
    duration_ms: u64,
    amp: f64,
    phase: &mut f64,
) -> (f64, f64, f64) {
    use sensed_hid::HidTransport;
    use sensed_proto::flydigi_v3::{build_realtime_motor, parse_operator_motion};
    let mut accel = Vec::<[f64; 3]>::new();
    let mut gyro = Vec::<[f64; 3]>::new();
    let mut buf = [0_u8; 64];
    let start = Instant::now();
    let mut next_frame = start;
    let total = Duration::from_millis(duration_ms);
    let settle = Duration::from_millis(70);

    while start.elapsed() < total {
        if Instant::now() >= next_frame {
            next_frame += Duration::from_millis(4);
            let mut frame = MotorFrame {
                route: sensed_core::TriggerRoute::Both,
                enable_trigger: false,
                enable_grips: freq_hz.is_some(),
                subframes: [sensed_core::MotorSubframe::default(); 8],
            };
            for sub in &mut frame.subframes {
                let v = if let Some(f) = freq_hz {
                    let s = (*phase).sin() * amp;
                    *phase = (*phase + std::f64::consts::TAU * f / 2000.0)
                        .rem_euclid(std::f64::consts::TAU);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        s.round().clamp(-112.0, 112.0) as i8
                    }
                } else {
                    0
                };
                *sub = sensed_core::MotorSubframe {
                    left_grip: v,
                    right_grip: v,
                    trigger: 0,
                };
            }
            let _ = tx.write_report(&build_realtime_motor(&frame, false));
        }
        loop {
            match tx.try_read_report(&mut buf) {
                Ok(n) if n > 0 => {
                    if let Some(m) = parse_operator_motion(&buf[..n])
                        && start.elapsed() >= settle
                    {
                        accel.push([
                            f64::from(m.accel_x),
                            f64::from(m.accel_y),
                            f64::from(m.accel_z),
                        ]);
                        gyro.push([
                            f64::from(m.gyro_x),
                            f64::from(m.gyro_y),
                            f64::from(m.gyro_z),
                        ]);
                    }
                }
                _ => break,
            }
        }
        std::thread::sleep(Duration::from_micros(400));
    }
    let rms_ac = |samples: &[[f64; 3]]| -> f64 {
        let n = samples.len();
        if n < 4 {
            return 0.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let nf = n as f64;
        let mut mean = [0.0_f64; 3];
        for s in samples {
            mean[0] += s[0];
            mean[1] += s[1];
            mean[2] += s[2];
        }
        mean[0] /= nf;
        mean[1] /= nf;
        mean[2] /= nf;
        let sum_sq: f64 = samples
            .iter()
            .map(|s| {
                let (dx, dy, dz) = (s[0] - mean[0], s[1] - mean[1], s[2] - mean[2]);
                dx * dx + dy * dy + dz * dz
            })
            .sum();
        (sum_sq / nf).sqrt()
    };
    let measured_secs = total.saturating_sub(settle).as_secs_f64();
    #[allow(clippy::cast_precision_loss)]
    let rate = if measured_secs > 0.0 {
        (accel.len() as f64) / measured_secs
    } else {
        0.0
    };
    (rate, rms_ac(&accel), rms_ac(&gyro))
}

fn run_vcm_sweep(band_ms: u64, amp: f64) -> io::Result<()> {
    use sensed_hid::HidTransport;
    use sensed_proto::flydigi_v3::{
        build_motor_disable, build_motor_enable, build_realtime_motor, build_set_raw_routing,
    };
    const SWEEP_HZ: &[f64] = &[
        30.0, 40.0, 50.0, 55.0, 60.0, 65.0, 70.0, 75.0, 80.0, 85.0, 90.0, 100.0, 110.0, 125.0,
        150.0, 185.0, 220.0, 280.0, 340.0, 400.0,
    ];
    let cands = discover_apex6_candidates();
    let cand = cands
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "No Flydigi APEX 6 Pro found"))?;
    let mut tx = LinuxHidTransport::open(&cand.path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "Cannot open {} exclusively ({e}). Stop the daemon first:\n  systemctl --user stop sensed.service && sensed calibrate && systemctl --user start sensed.service",
                cand.path.display()
            ),
        )
    })?;

    let _ = tx.write_report(&build_set_raw_routing(true));
    std::thread::sleep(Duration::from_millis(20));
    for pkt in build_motor_enable(true) {
        let _ = tx.write_report(&pkt);
    }
    std::thread::sleep(Duration::from_millis(50));

    let mut phase = 0.0_f64;
    let (idle_rate, idle_a, idle_g) = measure_imu_band(&mut tx, None, 900, amp, &mut phase);
    println!(
        "=== VCM Grip Resonance Sweep ({}, amp={amp:.0}/127) ===",
        cand.path.display()
    );
    println!(
        "IMU idle: rate={idle_rate:.1} Hz (Nyquist={:.1} Hz)  accel_rms={idle_a:.1}  gyro_rms={idle_g:.1}",
        idle_rate / 2.0
    );
    println!(
        "Note: above Nyquist, tones reflect broadband RMS/aliased envelope; confirm upper bands by hand."
    );
    println!();
    println!(
        "{:>6} | {:>8} | {:>7} | {:>8}",
        "Hz", "AccelRMS", "SNR_dB", "GyroRMS"
    );
    println!("{}", "-".repeat(38));

    let zero = MotorFrame {
        route: sensed_core::TriggerRoute::Both,
        enable_trigger: false,
        enable_grips: true,
        subframes: [sensed_core::MotorSubframe::default(); 8],
    };
    let mut bands = Vec::with_capacity(SWEEP_HZ.len());
    for &f in SWEEP_HZ {
        let (_rate, a_rms, g_rms) = measure_imu_band(&mut tx, Some(f), band_ms, amp, &mut phase);
        let snr = if idle_a > 0.1 && a_rms > 0.1 {
            20.0 * (a_rms / idle_a).log10()
        } else {
            0.0
        };
        println!("{f:>6.0} | {a_rms:>8.1} | {snr:>7.1} | {g_rms:>8.1}");
        bands.push((f, a_rms));
        let _ = tx.write_report(&build_realtime_motor(&zero, false));
        std::thread::sleep(Duration::from_millis(60));
    }

    let _ = tx.write_report(&build_realtime_motor(&zero, false));
    for pkt in build_motor_disable() {
        let _ = tx.write_report(&pkt);
    }
    let _ = tx.write_report(&build_set_raw_routing(false));

    if let Some(rec) = sensed_dsp::eq::analyze_resonance_sweep(idle_a, &bands) {
        println!();
        println!(
            "Detected primary resonance: f0={:.0} Hz (SNR={:.1} dB, +{:.1} dB over median)",
            rec.peak_hz, rec.peak_snr_db, rec.excess_db
        );
        println!("Optional TOML snippet to tame booming resonance (under [haptics] or profile):");
        println!("  vcm_eq_enabled = true");
        println!("  vcm_eq_freq_hz = {:.1}", rec.peak_hz);
        println!("  vcm_eq_gain_db = {:.1}", rec.recommended_gain_db);
        println!("  vcm_eq_q = {:.1}", rec.recommended_q);
    }
    Ok(())
}

fn parse_kv_f64(line: &str, key: &str) -> Option<f64> {
    let prefix = format!("{key}=");
    line.split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix)?.parse::<f64>().ok())
}

fn diagnose_dsp_telemetry() {
    println!("=== Recent DSP Telemetry Summary (journalctl) ===");
    let output = Command::new("journalctl")
        .args(["--user", "-u", "sensed.service", "--no-pager", "-n", "400"])
        .output();
    let Ok(out) = output else {
        println!("Could not invoke journalctl.");
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("DSP telemetry summary"))
        .collect();
    if lines.is_empty() {
        println!("No DSP telemetry summary lines found yet (logged on disconnect or shutdown).");
        return;
    }
    let mut total_ticks = 0_u64;
    let mut total_underruns = 0_u64;
    let mut worst_gr = 0.0_f64;
    let mut max_knee = 0.0_f64;
    let mut agc_weighted = 0.0_f64;
    for l in &lines {
        let ticks = parse_kv_f64(l, "ticks").unwrap_or(0.0);
        let und = parse_kv_f64(l, "underrun_ticks").unwrap_or(0.0);
        let agc = parse_kv_f64(l, "avg_agc_gain").unwrap_or(1.0);
        let gr = parse_kv_f64(l, "peak_gr_db").unwrap_or(0.0);
        let knee = parse_kv_f64(l, "soft_knee_pct").unwrap_or(0.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            total_ticks += ticks.max(0.0) as u64;
            total_underruns += und.max(0.0) as u64;
        }
        agc_weighted += agc * ticks;
        worst_gr = worst_gr.min(gr);
        max_knee = max_knee.max(knee);
    }
    #[allow(clippy::cast_precision_loss)]
    let avg_agc = if total_ticks > 0 {
        agc_weighted / (total_ticks as f64)
    } else {
        1.0
    };
    println!(
        "sessions={}  ticks={total_ticks}  underrun_ticks={total_underruns}  avg_agc_gain={avg_agc:.2}  worst_gr_db={worst_gr:.2}  max_soft_knee_pct={max_knee:.2}%",
        lines.len()
    );
    if total_underruns > 0 {
        println!(
            "- Tip: underruns detected; consider raising PipeWire quantum slightly (256 -> 512)."
        );
    } else {
        println!("- Audio continuity: clean (0 underrun ticks).");
    }
    if max_knee > 5.0 || worst_gr < -3.0 {
        println!(
            "- Headroom: limiter working hard; try lowering pcm_scale (0.85) or rms_target (55)."
        );
    } else {
        println!("- Headroom: healthy (peak GR {worst_gr:.2} dB, soft knee {max_knee:.2}%).");
    }
    if avg_agc > 1.8 {
        println!(
            "- Input level: quiet game audio (avg AGC {avg_agc:.2}x); safe to raise pcm_scale to 1.25."
        );
    } else {
        println!("- Input level: balanced (avg AGC {avg_agc:.2}x).");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_applies_enter_and_exit_hysteresis() {
        let mut d = SwitchDebouncer::default();
        let t0 = Instant::now();
        assert_eq!(d.update(Some("gta6".to_owned()), t0, 1500, 2000), None);
        assert_eq!(
            d.update(
                Some("gta6".to_owned()),
                t0 + Duration::from_millis(1000),
                1500,
                2000
            ),
            None
        );
        assert_eq!(
            d.update(
                Some("gta6".to_owned()),
                t0 + Duration::from_millis(1600),
                1500,
                2000
            )
            .as_deref(),
            Some("gta6")
        );
        assert_eq!(
            d.update(None, t0 + Duration::from_millis(2000), 1500, 2000)
                .as_deref(),
            Some("gta6")
        );
        assert_eq!(
            d.update(None, t0 + Duration::from_millis(4100), 1500, 2000),
            None
        );
    }

    #[test]
    fn ipc_socket_path_uses_per_uid_tmp_when_xdg_unset() {
        let uid = rustix::process::getuid().as_raw();
        let expected = PathBuf::from(format!("/tmp/sensed-{uid}/control.sock"));
        assert_eq!(ipc_socket_path_from(None), expected);
        assert_eq!(ipc_socket_path_from(Some("")), expected);
        assert_eq!(
            ipc_socket_path_from(Some("/run/user/1000")),
            PathBuf::from("/run/user/1000/sensed/control.sock")
        );
    }

    #[test]
    fn motor_half_scheduler_dispatches_4ms_and_flushes_overdue() {
        let mut sched = MotorHalfScheduler::default();
        let t0 = Instant::now();
        let f1 = MotorFrame {
            subframes: [sensed_core::MotorSubframe {
                trigger: 11,
                left_grip: 22,
                right_grip: 33,
            }; 8],
            ..MotorFrame::default()
        };
        let f2 = MotorFrame {
            subframes: [sensed_core::MotorSubframe {
                trigger: 44,
                left_grip: 55,
                right_grip: 66,
            }; 8],
            ..MotorFrame::default()
        };
        assert_eq!(sched.sleep_duration(t0), Duration::from_millis(1));
        assert_eq!(sched.schedule_second_half(f1, t0), None);
        assert_eq!(sched.take_if_due(t0 + Duration::from_millis(3)), None);
        assert_eq!(sched.take_if_due(t0 + Duration::from_millis(4)), Some(f1));
        assert_eq!(sched.schedule_second_half(f1, t0), None);
        assert_eq!(
            sched.schedule_second_half(f2, t0 + Duration::from_millis(8)),
            Some(f1)
        );
    }

    fn make_test_ipc_state() -> Arc<Mutex<IpcState>> {
        let mut tuned = HashMap::new();
        tuned.insert("default".to_owned(), HapticsProfile::default());
        tuned.insert("gta6".to_owned(), HapticsProfile::default());
        Arc::new(Mutex::new(IpcState {
            manual: None,
            wrapper_pin: None,
            max_rgb_override: None,
            rgb_enabled_override: None,
            auto_switch_override: None,
            reload_pending: false,
            battery_refresh_pending: false,
            controller_connected: true,
            bound_container: None,
            last_battery_refresh_at: None,
            last_test_at: None,
            last_game_active_at: None,
            last_snapshot: None,
            last_status: r#"{"schema":1}"#.to_owned(),
            profiles: vec!["default".to_owned(), "gta6".to_owned()],
            tuned_profiles: tuned,
            tune_dirty: false,
            unsupported_devices: Vec::new(),
            config_path: std::env::temp_dir().join("sensed-unused-test-config.toml"),
        }))
    }

    #[test]
    fn ipc_client_prunes_dead_pin_and_reload_clears_rgb_override() {
        let state = make_test_ipc_state();
        let (server, mut client) = UnixStream::pair().expect("pair");
        client.write_all(b"rgb.set_max 7\n").expect("write");
        handle_ipc_client(server, &state, None);
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).expect("read");
        assert_eq!(reply.trim(), "ok:rgb_max=7");

        let (server, mut client) = UnixStream::pair().expect("pair");
        client.write_all(b"profile.reload\n").expect("write");
        handle_ipc_client(server, &state, None);
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).expect("read");
        assert_eq!(reply.trim(), "ok:reloading");
        assert_eq!(state.lock().unwrap().max_rgb_override, None);

        let (server, mut client) = UnixStream::pair().expect("pair");
        client
            .write_all(b"profile.pin gta6 999999999\n")
            .expect("write");
        handle_ipc_client(server, &state, None);
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).expect("read");
        assert_eq!(reply.trim(), "ok:pin=gta6:999999999");

        let (server, mut client) = UnixStream::pair().expect("pair");
        client.write_all(b"status.get\n").expect("write");
        handle_ipc_client(server, &state, None);
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).expect("read");
        assert_eq!(state.lock().unwrap().wrapper_pin, None);
    }

    #[test]
    fn ipc_tune_and_haptics_test_enforce_safety_guards() {
        let state = make_test_ipc_state();
        let (tx, _rx) = mpsc::sync_channel(4);

        assert_eq!(
            dispatch_ipc_command(&["profile.tune", "../evil", "rms_target=50"], &state, None),
            "err:invalid_slug"
        );
        assert_eq!(
            dispatch_ipc_command(&["profile.tune", "gta6", "rms_target=NaN"], &state, None),
            "err:invalid_float"
        );
        assert_eq!(
            dispatch_ipc_command(&["profile.tune", "gta6", "rms_target=500"], &state, None),
            "ok:tuned=gta6:rms_target"
        );
        assert!((state.lock().unwrap().tuned_profiles["gta6"].rms_target - 112.0).abs() < 1e-6);
        assert!(state.lock().unwrap().tune_dirty);

        // haptics.test succeeds once, then cooldown rejects immediate repeat.
        assert_eq!(
            dispatch_ipc_command(&["haptics.test", "grip"], &state, Some(&tx)),
            "ok:test=grip"
        );
        assert_eq!(
            dispatch_ipc_command(&["haptics.test", "grip"], &state, Some(&tx)),
            "err:cooldown"
        );

        // Safe trigger pulse never exceeds 48.
        let pulse = ActiveTestPulse {
            target: HapticsTestTarget::All,
            started: Instant::now(),
            duration: Duration::from_millis(200),
            scale: 1.0,
        };
        let (_gl, _gr, lt, rt) = pulse.sample_if_active(Instant::now()).expect("active");
        assert!(lt.iter().all(|&s| s.unsigned_abs() <= 48));
        assert!(rt.iter().all(|&s| s.unsigned_abs() <= 48));
    }

    #[test]
    fn ipc_client_bounds_line_read_and_times_out_idle_peer() {
        let state = make_test_ipc_state();
        let (server, mut client) = UnixStream::pair().expect("pair");
        let payload = vec![b'x'; 2048];
        client.write_all(&payload).expect("write");
        drop(client);
        let start = Instant::now();
        handle_ipc_client(server, &state, None);
        assert!(start.elapsed() < Duration::from_millis(200));

        let (server, _idle_client) = UnixStream::pair().expect("pair");
        let start = Instant::now();
        handle_ipc_client(server, &state, None);
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn write_status_atomic_sets_0600_mode_and_valid_json() {
        let dir = std::env::temp_dir().join(format!("sensed-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let status_path = dir.join("status.json");
        let prof = HapticsProfile::default();
        let snap = build_status_snapshot(SnapshotMetrics {
            ctrl: None,
            active_slug: "default",
            source: ProfileSource::Default,
            prof: &prof,
            inputs_sent: 10,
            outputs_received: 5,
            audio_sink_ready: false,
            audio_capture_alive: false,
            overflow_drops: 0,
            stale_drops: 0,
            auto_pcm_gain: 1.0,
            limiter_gr_db: 0.0,
            rgb_enabled: true,
            auto_switch_enabled: true,
            tune_dirty: false,
            last_pcm_haptics_at: None,
            last_hid_output_at: None,
        });
        write_status_atomic(&status_path, &snap);

        let meta = fs::metadata(&status_path).expect("status.json metadata");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let raw = fs::read_to_string(&status_path).expect("read status.json");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["schema"], 1);
        assert_eq!(parsed["phase"], "waiting");
        assert_eq!(parsed["active_profile"], "default");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_lock_rejects_second_daemon_until_released() {
        let dir = std::env::temp_dir().join(format!("sensed-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create lock dir");
        let sock = dir.join("control.sock");
        let first = acquire_instance_lock(&sock).expect("first lock succeeds");
        let err = acquire_instance_lock(&sock).expect_err("second lock must fail");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        drop(first);
        let _second = acquire_instance_lock(&sock).expect("lock succeeds after drop");
        let _ = fs::remove_dir_all(&dir);
    }
}
