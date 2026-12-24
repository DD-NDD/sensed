//! Flydigi APEX 6 Pro (`k6`) HID transport, discovery, RGB backup, and `ControllerDriver`.
//!
//! Uses a mockable [`HidTransport`] trait so protocol tests run in CI without
//! physical hardware, and a zero-allocation stack buffer on the 2000 Hz `0x57` path.

#![deny(unsafe_code)]

pub mod actor;
#[cfg(unix)]
pub mod evdev;
#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub use windows::{
    WindowsHidTransport, WindowsXInputReader, discover_apex6_candidates,
    discover_unsupported_gamepads,
};

use sensed_core::{
    BatteryState, ControllerDriver, DeviceCapabilities, DriverInfo, MotionSample, MotorFrame,
    RgbColor, TriggerRoute,
};
use sensed_proto::flydigi_v3::{
    CMD_RAM_READ, CMD_RAM_WRITE, DEVICE_TYPE_APEX6_PRO, FEATURE_GRIP_HAPTICS, FEATURE_IMU,
    FEATURE_TRIGGER_HAPTICS, RAM_LIGHTING_ID, REPORT_LEN, build_get_info, build_motor_disable,
    build_motor_enable, build_realtime_motor, build_set_raw_routing, build_trigger_enable,
    parse_device_info, parse_operator_motion,
};
#[cfg(any(unix, test))]
use sensed_proto::flydigi_v3::{PRODUCT_ID, VENDOR_ID, VENDOR_USAGE_PAGE};
use sensed_proto::lighting::{
    RAM_CHUNK_SIZE, build_ram_info_request, build_ram_read_request, build_ram_write_abort,
    build_ram_write_begin, build_ram_write_chunk, build_ram_write_commit, build_solid_lighting_ram,
    parse_lighting_ram, parse_ram_block, parse_ram_commit, parse_ram_info, ram_crc32,
    ram_reply_payload,
};
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Enumerated vendor HID interface candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidCandidate {
    /// Device node path (e.g. `/dev/hidraw12`).
    pub path: PathBuf,
    /// USB vendor ID.
    pub vendor_id: u16,
    /// USB product ID.
    pub product_id: u16,
    /// USB interface number (`bInterfaceNumber`), e.g. `"02"`.
    pub interface_number: String,
    /// Optional serial string.
    pub serial: String,
    /// USB topology path (`container_id`).
    pub container_id: String,
}

/// Abstract HID output/input transport enabling mock tests without hardware.
pub trait HidTransport: Send {
    /// Writes a fixed 33-byte vendor output report (zero heap allocation).
    ///
    /// # Errors
    /// Returns an `io::Error` if the write fails.
    fn write_report(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()>;

    /// Non-blocking read of up to `buf.len()` bytes; returns `Ok(0)` when no report is queued.
    ///
    /// # Errors
    /// Returns an `io::Error` on disconnect or transport error.
    fn try_read_report(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// Linux `/dev/hidrawN` transport with `O_NONBLOCK | O_CLOEXEC` and exclusive `flock`.
#[cfg(unix)]
pub struct LinuxHidTransport {
    file: fs::File,
}

#[cfg(unix)]
impl LinuxHidTransport {
    /// Opens a `/dev/hidrawN` device exclusively.
    ///
    /// # Errors
    /// Returns an `io::Error` if the device cannot be opened or is held by another daemon.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x0008_0800) // O_CLOEXEC (0x80000) | O_NONBLOCK (0x800)
            .open(path)?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(io::Error::from)?;
        Ok(Self { file })
    }

    /// Duplicates the underlying `hidraw` descriptor so Reader and Writer actors can
    /// operate concurrently without sharing a mutex.
    ///
    /// # Errors
    /// Returns an `io::Error` if `dup()` fails.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
        })
    }
}

#[cfg(unix)]
impl HidTransport for LinuxHidTransport {
    fn write_report(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
        self.file.write_all(report)
    }

    fn try_read_report(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.file.read(buf) {
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

/// Decodes a USB HID report descriptor (HID 1.11 short/long items) and returns the
/// `(usage_page, usage_id)` active at the first top-level `Application` collection.
///
/// Resets local `Usage` on Main items and masks 32-bit extended usages with `0xFFFF`.
#[must_use]
pub fn report_descriptor_top_level_usage(desc: &[u8]) -> Option<(u16, u16)> {
    let mut usage_page: Option<u16> = None;
    let mut local_usage: Option<u16> = None;
    let mut stack: Vec<Option<u16>> = Vec::new();
    let mut collection_depth: usize = 0;
    let mut i: usize = 0;

    while let Some(&b) = desc.get(i) {
        if b == 0xFE {
            let Some(&data_size) = desc.get(i + 1) else {
                break;
            };
            let step = 3 + usize::from(data_size);
            if i + step > desc.len() {
                break;
            }
            i += step;
            continue;
        }

        let b_size = match b & 0x03 {
            3 => 4,
            n => usize::from(n),
        };
        let b_type = (b >> 2) & 0x03;
        let b_tag = (b >> 4) & 0x0F;

        if i + 1 + b_size > desc.len() {
            break;
        }
        let data = &desc[i + 1..i + 1 + b_size];
        let val: u32 = match b_size {
            0 => 0,
            1 => u32::from(data[0]),
            2 => u32::from(u16::from_le_bytes([data[0], data[1]])),
            4 => u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            _ => unreachable!(),
        };

        match b_type {
            // Main items
            0 => {
                if b_tag == 0x0A {
                    if collection_depth == 0 && val == 0x01 {
                        return usage_page.map(|up| (up, local_usage.unwrap_or(0)));
                    }
                    collection_depth += 1;
                } else if b_tag == 0x0C {
                    collection_depth = collection_depth.saturating_sub(1);
                }
                local_usage = None;
            }
            // Global items
            1 => match b_tag {
                0x00 => {
                    usage_page = u16::try_from(val).ok();
                }
                0x0A => stack.push(usage_page),
                0x0B => {
                    if let Some(saved) = stack.pop() {
                        usage_page = saved;
                    }
                }
                _ => {}
            },
            // Local items
            2 if b_tag == 0x00 && local_usage.is_none() => {
                local_usage = Some((val & 0xFFFF) as u16);
            }
            _ => {}
        }

        i += 1 + b_size;
    }

    None
}

/// Decodes a USB HID report descriptor (HID 1.11 short/long items) and returns the
/// global `Usage Page` active at the first top-level `Application` collection.
#[must_use]
pub fn report_descriptor_usage_page(desc: &[u8]) -> Option<u16> {
    report_descriptor_top_level_usage(desc).map(|(up, _)| up)
}

/// Returns `true` if a HID report descriptor declares a top-level Generic Desktop (`0x01`)
/// Joystick (`0x04`) or Gamepad (`0x05`) application collection.
#[must_use]
pub fn is_gamepad_descriptor(desc: &[u8]) -> bool {
    matches!(
        report_descriptor_top_level_usage(desc),
        Some((0x01, 0x04 | 0x05))
    )
}

/// Detected gamepad/joystick HID device lacking a native `sensed` driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedDevice {
    /// USB/Bluetooth vendor ID.
    pub vid: u16,
    /// USB/Bluetooth product ID.
    pub pid: u16,
    /// Reported `HID_NAME`.
    pub name: String,
    /// Device node path (e.g. `/dev/hidraw9`).
    pub hidraw_path: String,
}

/// Scans `/sys/class/hidraw` for attached Gamepad/Joystick devices not supported by `sensed`.
///
/// Strictly filters on top-level `0x01:0x04`/`0x01:0x05`, excludes `sensed`'s own virtual
/// `DualSense` (`0x054C:0x0CE6` with `HID_PHYS=sensed/input0`), and excludes `bound_container`.
#[cfg(unix)]
#[must_use]
pub fn discover_unsupported_gamepads(bound_container: Option<&str>) -> Vec<UnsupportedDevice> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return out;
    };
    for entry in entries.flatten() {
        let dev_dir = entry.path().join("device");
        let Ok(uevent) = fs::read_to_string(dev_dir.join("uevent")) else {
            continue;
        };
        let mut vid = 0_u16;
        let mut pid = 0_u16;
        let mut name = String::new();
        let mut phys = String::new();
        let mut uniq = String::new();
        for line in uevent.lines() {
            if let Some(id) = line.strip_prefix("HID_ID=") {
                let mut parts = id.split(':');
                let _bus = parts.next();
                vid = parts
                    .next()
                    .and_then(|s| u16::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
                pid = parts
                    .next()
                    .and_then(|s| u16::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
            } else if let Some(s) = line.strip_prefix("HID_NAME=") {
                s.trim().clone_into(&mut name);
            } else if let Some(s) = line.strip_prefix("HID_PHYS=") {
                s.trim().clone_into(&mut phys);
            } else if let Some(s) = line.strip_prefix("HID_UNIQ=") {
                s.trim().clone_into(&mut uniq);
            }
        }
        // Skip sensed's own virtual DualSense (UHID or USB/IP; hid-playstation reverses HID_UNIQ)
        // and the supported APEX 6 Pro family.
        if (vid == 0x054C
            && pid == 0x0CE6
            && (phys == "sensed/input0"
                || uniq.eq_ignore_ascii_case("02:53:45:4e:53:01")
                || uniq.eq_ignore_ascii_case("01:53:4e:45:53:02")))
            || (vid == VENDOR_ID && pid == PRODUCT_ID)
        {
            continue;
        }
        let Ok(desc) = fs::read(dev_dir.join("report_descriptor")) else {
            continue;
        };
        if !is_gamepad_descriptor(&desc) {
            continue;
        }
        if let Some(bound) = bound_container
            && let Ok(mut cur) = fs::canonicalize(&dev_dir)
        {
            let mut is_bound = false;
            loop {
                if cur.join("idVendor").exists() {
                    if cur.to_string_lossy() == bound {
                        is_bound = true;
                    }
                    break;
                }
                if !cur.pop() {
                    break;
                }
            }
            if is_bound {
                continue;
            }
        }
        if out
            .iter()
            .any(|d: &UnsupportedDevice| d.vid == vid && d.pid == pid && d.name == name)
        {
            continue;
        }
        out.push(UnsupportedDevice {
            vid,
            pid,
            name,
            hidraw_path: format!("/dev/{}", entry.file_name().to_string_lossy()),
        });
        if out.len() >= 16 {
            break;
        }
    }
    out.sort_by(|a, b| a.hidraw_path.cmp(&b.hidraw_path));
    out
}

/// Scans `/sys/class/hidraw` for APEX 6 Pro (`0x37D7:0x2502`) interfaces.
#[cfg(unix)]
#[must_use]
pub fn discover_apex6_candidates() -> Vec<HidCandidate> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return out;
    };
    for entry in entries.flatten() {
        let dev_dir = entry.path().join("device");
        let Ok(uevent) = fs::read_to_string(dev_dir.join("uevent")) else {
            continue;
        };
        let mut vid = 0_u16;
        let mut pid = 0_u16;
        let mut serial = String::new();
        for line in uevent.lines() {
            if let Some(id) = line.strip_prefix("HID_ID=") {
                let mut parts = id.split(':');
                let _bus = parts.next();
                vid = parts
                    .next()
                    .and_then(|s| u16::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
                pid = parts
                    .next()
                    .and_then(|s| u16::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
            } else if let Some(s) = line.strip_prefix("HID_UNIQ=") {
                s.clone_into(&mut serial);
            }
        }
        if vid != VENDOR_ID || pid != PRODUCT_ID {
            continue;
        }
        if let Ok(desc) = fs::read(dev_dir.join("report_descriptor")) {
            if report_descriptor_usage_page(&desc) != Some(VENDOR_USAGE_PAGE) {
                continue;
            }
        } else {
            continue;
        }
        let mut interface_number = String::new();
        let mut container_id = String::new();
        if let Ok(mut cur) = fs::canonicalize(&dev_dir) {
            loop {
                if interface_number.is_empty()
                    && let Ok(num) = fs::read_to_string(cur.join("bInterfaceNumber"))
                {
                    num.trim().clone_into(&mut interface_number);
                }
                if cur.join("idVendor").exists() {
                    container_id = cur.to_string_lossy().into_owned();
                    break;
                }
                if !cur.pop() {
                    break;
                }
            }
        }
        out.push(HidCandidate {
            path: PathBuf::from("/dev").join(entry.file_name()),
            vendor_id: vid,
            product_id: pid,
            interface_number,
            serial,
            container_id,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Selects a matching candidate, allowing USB <-> 2.4 GHz dongle hot-swap fallback
/// when `serial` is empty and exactly one matching controller is attached.
#[must_use]
pub fn select_candidate<'a>(
    candidates: &'a [HidCandidate],
    previous: Option<&HidCandidate>,
) -> Option<&'a HidCandidate> {
    if let Some(prev) = previous {
        let strict: Vec<&HidCandidate> = candidates
            .iter()
            .filter(|c| {
                c.vendor_id == prev.vendor_id
                    && c.product_id == prev.product_id
                    && c.interface_number == prev.interface_number
                    && if prev.serial.is_empty() {
                        c.container_id == prev.container_id
                    } else {
                        c.serial == prev.serial
                    }
            })
            .collect();
        if strict.len() == 1 {
            return strict.first().copied();
        }
        if strict.is_empty()
            && candidates.len() == 1
            && candidates[0].vendor_id == prev.vendor_id
            && candidates[0].product_id == prev.product_id
            && (prev.serial.is_empty() || candidates[0].serial.is_empty())
        {
            return candidates.first();
        }
        return None;
    }
    if candidates.len() == 1 {
        candidates.first()
    } else {
        None
    }
}

/// Non-blocking RGB lighting health state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RgbState {
    /// Normal operation.
    Ready,
    /// Paused because `max_rgb_writes` was reached (can resume via config reload).
    PausedAtLimit,
    /// Temporarily degraded after a RAM-4 write error (does not tear down haptics).
    Degraded,
}

/// Returns `true` when every RGB channel differs by at most `tolerance`.
#[must_use]
pub const fn color_within_tolerance(a: RgbColor, b: RgbColor, tolerance: u8) -> bool {
    a.r.abs_diff(b.r) <= tolerance
        && a.g.abs_diff(b.g) <= tolerance
        && a.b.abs_diff(b.b) <= tolerance
}

/// Concrete [`ControllerDriver`] for Flydigi APEX 6 Pro (`k6`, `DeviceType 0x96`).
pub struct Apex6Driver<T: HidTransport> {
    transport: T,
    info: DriverInfo,
    last_ef_at: Instant,
    write_retries: u64,
    dongle_wake_rearms: u64,
    rgb_state: RgbState,
    rgb_writes: u64,
    rgb_max_writes: u64,
    rgb_min_interval: Duration,
    rgb_color_tolerance: u8,
    last_rgb_color: Option<RgbColor>,
    rgb_backup: Option<Vec<u8>>,
    rgb_backup_path: Option<PathBuf>,
    rgb_dirty: bool,
    last_rgb_write_at: Option<Instant>,
}

impl<T: HidTransport> Apex6Driver<T> {
    /// Probes a transport with `0x01 GetInfo` and constructs a verified driver.
    ///
    /// # Errors
    /// Returns an `io::Error` if the device does not reply with a valid `0x96` identity.
    pub fn probe(mut transport: T) -> io::Result<Self> {
        transport.write_report(&build_get_info())?;
        let deadline = Instant::now() + Duration::from_millis(750);
        let mut buf = [0_u8; 64];
        while Instant::now() < deadline {
            let n = transport.try_read_report(&mut buf)?;
            if n == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            if let Some(parsed) = parse_device_info(&buf[..n])
                && parsed.device_type == DEVICE_TYPE_APEX6_PRO
            {
                let connection = if parsed.connection_mode == 0 {
                    "wired"
                } else {
                    "wireless"
                };
                let info = DriverInfo {
                    driver_id: "flydigi-apex6-pro",
                    model: format!(
                        "Flydigi APEX 6 Pro (k6, DeviceType {}, features 0x{:02X})",
                        parsed.device_type, parsed.features
                    ),
                    connection,
                    capabilities: DeviceCapabilities {
                        grip_haptics: (parsed.features & FEATURE_GRIP_HAPTICS) != 0,
                        trigger_haptics: (parsed.features & FEATURE_TRIGGER_HAPTICS) != 0,
                        imu: (parsed.features & FEATURE_IMU) != 0,
                        rgb_lightbar: true,
                        battery: parsed.battery.is_some(),
                    },
                    battery: parsed.battery,
                    firmware_main: Some(parsed.firmware_main),
                };
                return Ok(Self {
                    transport,
                    info,
                    last_ef_at: Instant::now(),
                    write_retries: 0,
                    dongle_wake_rearms: 0,
                    rgb_state: RgbState::Ready,
                    rgb_writes: 0,
                    rgb_max_writes: 3000,
                    rgb_min_interval: Duration::from_millis(1500),
                    rgb_color_tolerance: 12,
                    last_rgb_color: None,
                    rgb_backup: None,
                    rgb_backup_path: None,
                    rgb_dirty: false,
                    last_rgb_write_at: None,
                });
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "APEX 6 Pro did not answer 0x01 GetInfo",
        ))
    }

    /// Consumes the driver, returning the underlying transport (for actor split after probe).
    #[must_use]
    pub fn into_transport(self) -> T {
        self.transport
    }

    /// Configures RGB rate limiting and per-channel tolerance.
    pub fn set_rgb_policy(&mut self, min_interval: Duration, color_tolerance: u8) {
        self.rgb_min_interval = min_interval;
        self.rgb_color_tolerance = color_tolerance;
    }

    /// Updates the RGB write ceiling (`0` = unlimited) and resumes if paused.
    pub fn set_max_rgb_writes(&mut self, max_writes: u64) {
        self.rgb_max_writes = max_writes;
        if self.rgb_state == RgbState::PausedAtLimit
            && (max_writes == 0 || self.rgb_writes < max_writes)
        {
            self.rgb_state = RgbState::Ready;
        }
    }

    /// Returns current transient write retry count.
    #[must_use]
    pub const fn write_retries(&self) -> u64 {
        self.write_retries
    }

    /// Returns how many times `0x53` was automatically re-armed after dongle sleep.
    #[must_use]
    pub const fn dongle_wake_rearms(&self) -> u64 {
        self.dongle_wake_rearms
    }

    /// Returns current RGB health state.
    #[must_use]
    pub const fn rgb_state(&self) -> RgbState {
        self.rgb_state
    }

    /// Returns successful RGB RAM-4 write count.
    #[must_use]
    pub const fn rgb_writes(&self) -> u64 {
        self.rgb_writes
    }

    /// Enables or disables raw `0xEF` IMU operator streaming.
    ///
    /// # Errors
    /// Returns an `io::Error` if the transport write fails.
    pub fn set_raw_imu(&mut self, enable: bool) -> io::Result<()> {
        self.write_with_retry(&build_set_raw_routing(enable))
    }

    /// Enables or disables a specific trigger side via `0x53` with transient retry.
    ///
    /// # Errors
    /// Returns an `io::Error` if all retry attempts fail.
    pub fn set_trigger_side(&mut self, side: TriggerRoute, enable: bool) -> io::Result<()> {
        self.write_with_retry(&build_trigger_enable(side, enable))
    }

    /// Drains queued HID input reports, demuxing `0xEF` IMU samples, `0x01` battery
    /// refreshes, and detecting dongle sleep -> wake transitions to re-arm `0x53`.
    ///
    /// # Errors
    /// Returns an `io::Error` on disconnect or transport failure.
    pub fn poll_incoming(&mut self) -> io::Result<Option<MotionSample>> {
        let mut buf = [0_u8; 64];
        let mut latest_motion = None;
        for _ in 0..32 {
            let n = self.transport.try_read_report(&mut buf)?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            if let Some(sample) = parse_operator_motion(slice) {
                let now = Instant::now();
                if now.duration_since(self.last_ef_at) > Duration::from_millis(1500) {
                    let _ = self.set_haptics_enabled(true);
                    self.dongle_wake_rearms += 1;
                }
                self.last_ef_at = now;
                latest_motion = Some(sample);
                continue;
            }
            if let Some(parsed) = parse_device_info(slice)
                && parsed.device_type == DEVICE_TYPE_APEX6_PRO
                && let Some(bat) = parsed.battery
            {
                self.info.battery = Some(bat);
                self.info.capabilities.battery = true;
            }
        }
        Ok(latest_motion)
    }

    /// Saves the device's original RAM-4 lighting payload to `backup_path` (restoring any
    /// stale backup left behind by a prior crash).
    pub fn init_rgb_backup(&mut self, backup_path: &Path) {
        self.rgb_backup_path = Some(backup_path.to_path_buf());
        if let Ok(current) = self.read_ram(RAM_LIGHTING_ID)
            && parse_lighting_ram(&current).is_some()
        {
            if let Ok(stale) = fs::read(backup_path)
                && parse_lighting_ram(&stale).is_some()
                && stale != current
            {
                if self.write_ram(RAM_LIGHTING_ID, &stale).is_ok() {
                    self.rgb_backup = Some(stale);
                }
            } else {
                if let Some(parent) = backup_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let tmp_path = backup_path.with_extension("bin.tmp");
                if fs::write(&tmp_path, &current).is_ok() {
                    let _ = fs::rename(&tmp_path, backup_path);
                }
                self.rgb_backup = Some(current);
            }
        }
    }

    /// Restores the backed-up RAM-4 lighting config on clean shutdown.
    pub fn restore_rgb_backup(&mut self) {
        if !self.rgb_dirty {
            if self.rgb_backup.is_some()
                && let Some(p) = &self.rgb_backup_path
            {
                let _ = fs::remove_file(p);
            }
            return;
        }
        if let Some(backup) = self.rgb_backup.clone()
            && self.write_ram(RAM_LIGHTING_ID, &backup).is_ok()
            && let Some(p) = &self.rgb_backup_path
        {
            let _ = fs::remove_file(p);
        }
    }

    fn write_with_retry(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
        for attempt in 0..3 {
            match self.transport.write_report(report) {
                Ok(()) => return Ok(()),
                Err(e) if attempt < 2 => {
                    self.write_retries += 1;
                    tracing::debug!(attempt, error = %e, "retrying transient HID write");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    fn ram_exchange(&mut self, req: &[u8; REPORT_LEN], cmd: u8, mode: u8) -> io::Result<[u8; 28]> {
        self.write_with_retry(req)?;
        let deadline = Instant::now() + Duration::from_millis(750);
        let mut buf = [0_u8; 64];
        while Instant::now() < deadline {
            let n = self.transport.try_read_report(&mut buf)?;
            if n == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            if let Some(payload) = ram_reply_payload(&buf[..n], cmd, mode) {
                return Ok(payload);
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "RAM reply timeout"))
    }

    fn read_ram(&mut self, ram_id: u8) -> io::Result<Vec<u8>> {
        let info_p = self.ram_exchange(&build_ram_info_request(ram_id), CMD_RAM_READ, 1)?;
        let info = parse_ram_info(&info_p);
        if info.status != 0 || info.ram_id != ram_id || info.length == 0 || info.length > 4096 {
            return Err(io::Error::other("device refused RAM info request"));
        }
        let target_len = usize::from(info.length);
        let mut data = Vec::with_capacity(target_len);
        for index in 0_u8..=255 {
            if data.len() >= target_len {
                break;
            }
            let p = self.ram_exchange(&build_ram_read_request(ram_id, index), CMD_RAM_READ, 0)?;
            let blk = parse_ram_block(&p);
            if blk.status != 0 || blk.index != index || blk.data.is_empty() {
                return Err(io::Error::other("invalid RAM block reply"));
            }
            let take = blk.data.len().min(target_len - data.len());
            data.extend_from_slice(&blk.data[..take]);
        }
        if ram_crc32(&data) != info.crc32 {
            return Err(io::Error::other("RAM CRC-32 mismatch"));
        }
        Ok(data)
    }

    fn write_ram(&mut self, ram_id: u8, data: &[u8]) -> io::Result<()> {
        let len = u16::try_from(data.len()).map_err(io::Error::other)?;
        let crc = ram_crc32(data);
        let begin = self.ram_exchange(&build_ram_write_begin(ram_id, len, crc), CMD_RAM_WRITE, 0);
        if begin.is_ok_and(|p| p[1] == 0) {
            for (i, chunk) in data.chunks(RAM_CHUNK_SIZE).enumerate() {
                let offset = u16::try_from(i * RAM_CHUNK_SIZE).map_err(io::Error::other)?;
                let ok = self
                    .ram_exchange(&build_ram_write_chunk(offset, chunk), CMD_RAM_WRITE, 1)
                    .is_ok_and(|p| p[1] == 0);
                if !ok {
                    let _ = self.transport.write_report(&build_ram_write_abort());
                    return Err(io::Error::other("RAM write chunk rejected"));
                }
            }
            let commit_p =
                self.ram_exchange(&build_ram_write_commit(len, crc), CMD_RAM_WRITE, 2)?;
            let commit = parse_ram_commit(&commit_p);
            if commit.status == 0 && commit.length == len && commit.crc32 == crc {
                return Ok(());
            }
        }
        let _ = self.transport.write_report(&build_ram_write_abort());
        Err(io::Error::other("RAM write aborted"))
    }
}

impl<T: HidTransport> ControllerDriver for Apex6Driver<T> {
    type Error = io::Error;

    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn set_haptics_enabled(&mut self, enabled: bool) -> Result<(), Self::Error> {
        let packets = if enabled {
            build_motor_enable(true)
        } else {
            build_motor_disable()
        };
        for pkt in &packets {
            self.write_with_retry(pkt)?;
        }
        Ok(())
    }

    fn write_motor_frame(&mut self, frame: &MotorFrame) -> Result<(), Self::Error> {
        let pkt = build_realtime_motor(frame, false);
        self.write_with_retry(&pkt)
    }

    fn poll_battery(&mut self) -> Result<Option<BatteryState>, Self::Error> {
        self.write_with_retry(&build_get_info())?;
        Ok(self.info.battery)
    }

    fn set_lightbar(&mut self, color: RgbColor) -> Result<(), Self::Error> {
        if self.rgb_max_writes > 0 && self.rgb_writes >= self.rgb_max_writes {
            self.rgb_state = RgbState::PausedAtLimit;
            return Ok(());
        }
        if let Some(last) = self.last_rgb_write_at
            && last.elapsed() < self.rgb_min_interval
        {
            return Ok(());
        }
        if let Some(prev) = self.last_rgb_color
            && color_within_tolerance(prev, color, self.rgb_color_tolerance)
        {
            return Ok(());
        }
        let ram = build_solid_lighting_ram(color, 100, false);
        self.rgb_dirty = true;
        match self.write_ram(RAM_LIGHTING_ID, &ram) {
            Ok(()) => {
                self.rgb_writes += 1;
                self.rgb_state = RgbState::Ready;
                self.last_rgb_color = Some(color);
                self.last_rgb_write_at = Some(Instant::now());
                Ok(())
            }
            Err(e) => {
                // Never tear down the haptics session on lighting errors.
                self.rgb_state = RgbState::Degraded;
                tracing::warn!(error = %e, "RGB RAM-4 write failed; continuing haptics");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sensed_proto::flydigi_v3::{CMD_GET_INFO, FRAME_LEN, MAGIC_0, MAGIC_1, frame_checksum};
    use std::collections::VecDeque;

    struct MockTransport {
        replies: VecDeque<[u8; REPORT_LEN]>,
        fail_first_write: bool,
        writes: usize,
        connection_mode: u8,
        ram_data: Vec<u8>,
        commit_status: u8,
        staged_ram: Vec<u8>,
        staged_len: usize,
        staged_crc: u32,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                replies: VecDeque::new(),
                fail_first_write: false,
                writes: 0,
                connection_mode: 0,
                ram_data: Vec::new(),
                commit_status: 0,
                staged_ram: Vec::new(),
                staged_len: 0,
                staged_crc: 0,
            }
        }

        fn push_reply(replies: &mut VecDeque<[u8; REPORT_LEN]>, cmd: u8, payload: &[u8]) {
            let mut r = [0_u8; REPORT_LEN];
            r[1] = MAGIC_0;
            r[2] = MAGIC_1;
            r[3] = cmd;
            let n = payload.len().min(27);
            r[4..4 + n].copy_from_slice(&payload[..n]);
            let frame: [u8; FRAME_LEN] = r[1..].try_into().expect("slice");
            r[32] = frame_checksum(&frame);
            replies.push_back(r);
        }
    }

    impl HidTransport for MockTransport {
        fn write_report(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
            self.writes += 1;
            if self.fail_first_write {
                self.fail_first_write = false;
                return Err(io::Error::other("transient RF blip"));
            }
            match report[3] {
                CMD_GET_INFO => {
                    let mut r = [0_u8; REPORT_LEN];
                    r[1] = MAGIC_0;
                    r[2] = MAGIC_1;
                    r[3] = CMD_GET_INFO;
                    r[4] = 1;
                    r[6] = DEVICE_TYPE_APEX6_PRO;
                    r[7] = self.connection_mode;
                    r[12] = 0x07; // discharging 70%
                    r[30] = 0x9F;
                    let frame: [u8; FRAME_LEN] = r[1..].try_into().expect("slice");
                    r[32] = frame_checksum(&frame);
                    self.replies.push_back(r);
                }
                CMD_RAM_READ => match report[5] {
                    1 => {
                        let len = u16::try_from(self.ram_data.len()).unwrap_or(0);
                        let crc = ram_crc32(&self.ram_data);
                        let mut p = [0_u8; 10];
                        p[0] = 1;
                        p[1] = u8::from(self.ram_data.is_empty());
                        p[2] = report[6];
                        p[4..6].copy_from_slice(&len.to_le_bytes());
                        p[6..10].copy_from_slice(&crc.to_le_bytes());
                        Self::push_reply(&mut self.replies, CMD_RAM_READ, &p);
                    }
                    0 => {
                        let idx = report[7];
                        let start = usize::from(idx) * RAM_CHUNK_SIZE;
                        let end = (start + RAM_CHUNK_SIZE).min(self.ram_data.len());
                        let chunk = if start < end {
                            &self.ram_data[start..end]
                        } else {
                            &[]
                        };
                        let mut p = vec![0_u8; 8 + chunk.len()];
                        p[0] = 0;
                        p[1] = u8::from(chunk.is_empty());
                        p[2] = report[6];
                        p[6] = idx;
                        p[7] = u8::try_from(chunk.len()).unwrap_or(0);
                        p[8..].copy_from_slice(chunk);
                        Self::push_reply(&mut self.replies, CMD_RAM_READ, &p);
                    }
                    _ => {}
                },
                CMD_RAM_WRITE => match report[5] {
                    0 => {
                        self.staged_len = usize::from(u16::from_le_bytes([report[7], report[8]]));
                        self.staged_crc =
                            u32::from_le_bytes([report[9], report[10], report[11], report[12]]);
                        self.staged_ram.clear();
                        Self::push_reply(&mut self.replies, CMD_RAM_WRITE, &[0, 0]);
                    }
                    1 => {
                        let count = usize::from(report[8]);
                        self.staged_ram.extend_from_slice(&report[9..9 + count]);
                        Self::push_reply(&mut self.replies, CMD_RAM_WRITE, &[1, 0]);
                    }
                    2 => {
                        if self.commit_status == 0
                            && self.staged_ram.len() == self.staged_len
                            && ram_crc32(&self.staged_ram) == self.staged_crc
                        {
                            self.ram_data = self.staged_ram.clone();
                        }
                        let mut p = [0_u8; 10];
                        p[0] = 2;
                        p[1] = self.commit_status;
                        p[4..6].copy_from_slice(&report[6..8]);
                        p[6..10].copy_from_slice(&report[8..12]);
                        Self::push_reply(&mut self.replies, CMD_RAM_WRITE, &p);
                    }
                    _ => {}
                },
                _ => {}
            }
            Ok(())
        }

        fn try_read_report(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(r) = self.replies.pop_front() {
                let n = buf.len().min(r.len());
                buf[..n].copy_from_slice(&r[..n]);
                Ok(n)
            } else {
                Ok(0)
            }
        }
    }

    #[test]
    fn probe_retry_and_hot_swap_selection() {
        let mut driver = Apex6Driver::probe(MockTransport::new()).expect("probe ok");
        assert_eq!(driver.info().connection, "wired");
        assert_eq!(driver.info().battery.expect("bat").percent, 70);
        driver.transport.fail_first_write = true;
        driver
            .write_motor_frame(&MotorFrame::default())
            .expect("retry ok");
        assert_eq!(driver.write_retries(), 1);

        let mut wireless_transport = MockTransport::new();
        wireless_transport.connection_mode = 1;
        let wireless_driver = Apex6Driver::probe(wireless_transport).expect("probe wireless");
        assert_eq!(wireless_driver.info().connection, "wireless");

        let dongle = HidCandidate {
            path: PathBuf::from("/dev/hidraw11"),
            vendor_id: VENDOR_ID,
            product_id: PRODUCT_ID,
            interface_number: "02".to_owned(),
            serial: String::new(),
            container_id: "usb-1".to_owned(),
        };
        let wired_diff_iface = HidCandidate {
            path: PathBuf::from("/dev/hidraw12"),
            interface_number: "03".to_owned(),
            serial: "APEX6-SERIAL".to_owned(),
            container_id: "usb-2".to_owned(),
            ..dongle.clone()
        };
        assert_eq!(
            select_candidate(std::slice::from_ref(&wired_diff_iface), Some(&dongle))
                .map(|c| &c.path),
            Some(&wired_diff_iface.path)
        );
        assert_eq!(
            select_candidate(std::slice::from_ref(&dongle), Some(&wired_diff_iface))
                .map(|c| &c.path),
            Some(&dongle.path)
        );
        // Two non-empty mismatching serials must NOT cross-match.
        let other_wired = HidCandidate {
            serial: "OTHER-SERIAL".to_owned(),
            ..wired_diff_iface.clone()
        };
        assert!(
            select_candidate(std::slice::from_ref(&other_wired), Some(&wired_diff_iface)).is_none()
        );
    }

    #[test]
    fn report_descriptor_filters_vendor_vs_gamepad_and_keyboard() {
        // Generic Desktop (0x01), Game Pad (0x05), Collection Application (0x01), End Collection
        let gamepad_desc = [0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0xC0];
        assert_eq!(report_descriptor_usage_page(&gamepad_desc), Some(0x0001));

        // Generic Desktop (0x01), Keyboard (0x06), Collection Application (0x01), End Collection
        let keyboard_desc = [0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0xC0];
        let gamepad_desc = [0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0xC0];
        let joystick_desc = [0x05, 0x01, 0x09, 0x04, 0xA1, 0x01, 0xC0];
        let mouse_desc = [0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0xC0];
        let ext_gamepad = [0x05, 0x01, 0x0B, 0x05, 0x00, 0x01, 0x00, 0xA1, 0x01, 0xC0];
        assert_eq!(report_descriptor_usage_page(&keyboard_desc), Some(0x0001));
        assert!(is_gamepad_descriptor(&gamepad_desc));
        assert!(is_gamepad_descriptor(&joystick_desc));
        assert!(is_gamepad_descriptor(&ext_gamepad));
        assert!(!is_gamepad_descriptor(&keyboard_desc));
        assert!(!is_gamepad_descriptor(&mouse_desc));

        // Vendor-defined (0xFFA0), Usage (0x01), Collection Application (0x01), End Collection
        let vendor_desc = [0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0xC0];
        assert_eq!(
            report_descriptor_usage_page(&vendor_desc),
            Some(VENDOR_USAGE_PAGE)
        );

        // No Application collection -> None
        assert_eq!(report_descriptor_usage_page(&[0x06, 0xA0, 0xFF]), None);
    }

    #[test]
    fn driver_stale_backup_stores_stale_and_rejects_nonzero_commit_status() {
        let stale = build_solid_lighting_ram(
            RgbColor {
                r: 10,
                g: 20,
                b: 30,
            },
            80,
            false,
        );
        let crashed = build_solid_lighting_ram(RgbColor { r: 255, g: 0, b: 0 }, 100, false);

        let mut transport = MockTransport::new();
        transport.ram_data = crashed;
        let mut driver = Apex6Driver::probe(transport).expect("probe");

        let backup_path = std::env::temp_dir().join(format!(
            "sensed-hid-lib-test-{}-{}.bin",
            std::process::id(),
            "stale"
        ));
        let _ = fs::remove_file(&backup_path);
        fs::write(&backup_path, &stale).expect("write stale");

        driver.init_rgb_backup(&backup_path);
        assert_eq!(driver.rgb_backup.as_deref(), Some(stale.as_slice()));
        assert_eq!(driver.transport.ram_data, stale);

        // Verify non-zero commit status fails write_ram.
        driver.transport.commit_status = 1;
        assert!(driver.write_ram(RAM_LIGHTING_ID, &stale).is_err());

        let _ = fs::remove_file(&backup_path);
    }
}
