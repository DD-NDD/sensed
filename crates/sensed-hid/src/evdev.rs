//! Pure-Rust Linux `evdev` gamepad reader and `DualSense` input mapper.
//!
//! Reads `/dev/input/eventN` non-blocking, optionally grabs exclusively with
//! `EVIOCGRAB` (always released on `Drop`), normalizes axes via `EVIOCGABS`,
//! and maps Xbox/Flydigi controls directly to [`DualSenseInputState`].

use sensed_proto::dualsense::{DualSenseInputState, dpad_to_hat};
use sensed_proto::flydigi_v3::{PRODUCT_ID, VENDOR_ID};
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const BTN_SOUTH: u16 = 0x130; // BTN_A
const BTN_EAST: u16 = 0x131; // BTN_B
// Linux `xpad` preserves historical BTN_X/BTN_Y codes (their NORTH/WEST aliases are inverted
// relative to physical Xbox X=left/Square and Y=top/Triangle positions).
const BTN_X: u16 = 0x133;
const BTN_Y: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13A;
const BTN_START: u16 = 0x13B;
const BTN_MODE: u16 = 0x13C;
const BTN_THUMBL: u16 = 0x13D;
const BTN_THUMBR: u16 = 0x13E;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;

// Linux UABI ioctl constants (`<linux/input.h>`).
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const EVIOCGABS_BASE: libc::c_ulong = 0x8018_4540;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// Discovered physical gamepad `evdev` interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvdevCandidate {
    /// Device node path (e.g. `/dev/input/event26`).
    pub path: PathBuf,
    /// Human-readable device name from sysfs.
    pub name: String,
    /// USB vendor ID.
    pub vendor_id: u16,
    /// USB product ID.
    pub product_id: u16,
}

/// Axis calibration range read from `EVIOCGABS` (with safe defaults for Xbox pads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsAxisRange {
    /// Minimum raw value.
    pub min: i32,
    /// Maximum raw value.
    pub max: i32,
    /// Center deadzone (`flat`).
    pub flat: i32,
}

impl AbsAxisRange {
    /// Standard signed 16-bit thumbstick axis range.
    pub const STICK_DEFAULT: Self = Self {
        min: -32768,
        max: 32767,
        flat: 128,
    };
    /// Standard 8-bit trigger axis range.
    pub const TRIGGER_DEFAULT: Self = Self {
        min: 0,
        max: 255,
        flat: 0,
    };

    /// Normalizes a raw stick sample into `0..=255` (`128` = neutral center).
    #[must_use]
    pub fn normalize_stick(self, raw: i32) -> u8 {
        if self.max <= self.min {
            return 128;
        }
        let mid = i64::midpoint(i64::from(self.min), i64::from(self.max));
        let centered = i64::from(raw) - mid;
        if centered.abs() <= i64::from(self.flat) {
            return 128;
        }
        let span = (i64::from(self.max) - i64::from(self.min)).max(1);
        let scaled = ((i64::from(raw) - i64::from(self.min)) * 255 + span / 2) / span;
        u8::try_from(scaled.clamp(0, 255)).unwrap_or(128)
    }

    /// Normalizes a raw trigger sample into `0..=255` (`0` = released).
    #[must_use]
    pub fn normalize_trigger(self, raw: i32) -> u8 {
        if self.max <= self.min {
            return 0;
        }
        let span = (i64::from(self.max) - i64::from(self.min)).max(1);
        let scaled = ((i64::from(raw) - i64::from(self.min)) * 255) / span;
        u8::try_from(scaled.clamp(0, 255)).unwrap_or(0)
    }
}

/// Pure-Rust stateful translator converting Linux `input_event` records to [`DualSenseInputState`].
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct EvdevState {
    state: DualSenseInputState,
    hat_x: i32,
    hat_y: i32,
    dpad_up: bool,
    dpad_down: bool,
    dpad_left: bool,
    dpad_right: bool,
    lx_range: AbsAxisRange,
    ly_range: AbsAxisRange,
    rx_range: AbsAxisRange,
    ry_range: AbsAxisRange,
    l2_range: AbsAxisRange,
    r2_range: AbsAxisRange,
}

impl Default for EvdevState {
    fn default() -> Self {
        Self {
            state: DualSenseInputState::default(),
            hat_x: 0,
            hat_y: 0,
            dpad_up: false,
            dpad_down: false,
            dpad_left: false,
            dpad_right: false,
            lx_range: AbsAxisRange::STICK_DEFAULT,
            ly_range: AbsAxisRange::STICK_DEFAULT,
            rx_range: AbsAxisRange::STICK_DEFAULT,
            ry_range: AbsAxisRange::STICK_DEFAULT,
            l2_range: AbsAxisRange::TRIGGER_DEFAULT,
            r2_range: AbsAxisRange::TRIGGER_DEFAULT,
        }
    }
}

impl EvdevState {
    /// Returns the latest mapped `DualSense` input snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> &DualSenseInputState {
        &self.state
    }

    /// Updates axis calibration for one Linux `ABS_*` code.
    pub fn set_axis_range(&mut self, code: u16, range: AbsAxisRange) {
        match code {
            ABS_X => self.lx_range = range,
            ABS_Y => self.ly_range = range,
            ABS_Z => self.l2_range = range,
            ABS_RX => self.rx_range = range,
            ABS_RY => self.ry_range = range,
            ABS_RZ => self.r2_range = range,
            _ => {}
        }
    }

    /// Applies one decoded `(type, code, value)` Linux input event.
    /// Returns `true` if the state changed.
    pub fn apply_event(&mut self, ev_type: u16, code: u16, value: i32) -> bool {
        match ev_type {
            EV_KEY => self.apply_key(code, value != 0),
            EV_ABS => self.apply_abs(code, value),
            _ => false,
        }
    }

    fn apply_key(&mut self, code: u16, pressed: bool) -> bool {
        match code {
            BTN_SOUTH => self.state.cross = pressed,
            BTN_EAST => self.state.circle = pressed,
            BTN_X => self.state.square = pressed,
            BTN_Y => self.state.triangle = pressed,
            BTN_TL => self.state.l1 = pressed,
            BTN_TR => self.state.r1 = pressed,
            BTN_TL2 => self.state.l2_btn = pressed,
            BTN_TR2 => self.state.r2_btn = pressed,
            BTN_SELECT => self.state.create = pressed,
            BTN_START => self.state.options = pressed,
            BTN_MODE => self.state.ps = pressed,
            BTN_THUMBL => self.state.l3 = pressed,
            BTN_THUMBR => self.state.r3 = pressed,
            BTN_DPAD_UP => {
                self.dpad_up = pressed;
                self.hat_y = i32::from(self.dpad_down) - i32::from(self.dpad_up);
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            BTN_DPAD_DOWN => {
                self.dpad_down = pressed;
                self.hat_y = i32::from(self.dpad_down) - i32::from(self.dpad_up);
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            BTN_DPAD_LEFT => {
                self.dpad_left = pressed;
                self.hat_x = i32::from(self.dpad_right) - i32::from(self.dpad_left);
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            BTN_DPAD_RIGHT => {
                self.dpad_right = pressed;
                self.hat_x = i32::from(self.dpad_right) - i32::from(self.dpad_left);
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            _ => return false,
        }
        true
    }

    fn apply_abs(&mut self, code: u16, value: i32) -> bool {
        match code {
            ABS_X => self.state.lx = self.lx_range.normalize_stick(value),
            ABS_Y => self.state.ly = self.ly_range.normalize_stick(value),
            ABS_RX => self.state.rx = self.rx_range.normalize_stick(value),
            ABS_RY => self.state.ry = self.ry_range.normalize_stick(value),
            ABS_Z => self.state.l2 = self.l2_range.normalize_trigger(value),
            ABS_RZ => self.state.r2 = self.r2_range.normalize_trigger(value),
            ABS_HAT0X => {
                self.hat_x = value;
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            ABS_HAT0Y => {
                self.hat_y = value;
                self.state.hat = dpad_to_hat(self.hat_x, self.hat_y);
            }
            _ => return false,
        }
        true
    }
}

/// Scans `/sys/class/input/event*` for attached Flydigi APEX 6 Pro gamepad nodes
/// (excluding synthetic keyboard and mouse sub-devices).
#[must_use]
pub fn discover_apex6_evdev() -> Vec<EvdevCandidate> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return out;
    };
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let file_name = name_os.to_string_lossy();
        if !file_name.starts_with("event") {
            continue;
        }
        let dev = entry.path().join("device");
        let vid = fs::read_to_string(dev.join("id/vendor"))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        let pid = fs::read_to_string(dev.join("id/product"))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        if vid != VENDOR_ID || pid != PRODUCT_ID {
            continue;
        }
        let dev_name = fs::read_to_string(dev.join("name")).map_or_default(|s| s.trim().to_owned());
        let lower = dev_name.to_ascii_lowercase();
        if lower.contains("keyboard") || lower.contains("mouse") {
            continue;
        }
        // Require non-zero ABS capabilities to confirm this is the gamepad node.
        let abs_caps = fs::read_to_string(dev.join("capabilities/abs")).unwrap_or_default();
        if abs_caps.trim().is_empty() || abs_caps.trim() == "0" {
            continue;
        }
        out.push(EvdevCandidate {
            path: PathBuf::from("/dev/input").join(file_name.as_ref()),
            name: dev_name,
            vendor_id: vid,
            product_id: pid,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Non-blocking Linux `/dev/input/eventN` reader with RAII `EVIOCGRAB` release.
pub struct LinuxEvdevInput {
    file: fs::File,
    grabbed: bool,
    state: EvdevState,
    path: PathBuf,
}

impl LinuxEvdevInput {
    /// Opens an `evdev` gamepad node, queries `EVIOCGABS` ranges, and optionally grabs it
    /// exclusively so games only see the virtual `DualSense`.
    ///
    /// # Errors
    /// Returns an `io::Error` if opening or grabbing fails.
    pub fn open(path: &Path, grab: bool) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0008_0800) // O_CLOEXEC | O_NONBLOCK
            .open(path)?;
        let mut state = EvdevState::default();
        for axis in [
            ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ, ABS_HAT0X, ABS_HAT0Y,
        ] {
            if let Some((range, initial_value)) = query_abs_range(&file, axis) {
                state.set_axis_range(axis, range);
                state.apply_event(EV_ABS, axis, initial_value);
            }
        }
        let mut grabbed = false;
        if grab {
            set_grab(&file, true)?;
            grabbed = true;
        }
        Ok(Self {
            file,
            grabbed,
            state,
            path: path.to_path_buf(),
        })
    }

    /// Returns the `/dev/input/eventN` path backing this reader.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the latest mapped `DualSense` input snapshot.
    #[must_use]
    pub const fn state(&self) -> &DualSenseInputState {
        self.state.snapshot()
    }

    /// Drains all currently queued `input_event` structs (`24 B` each on 64-bit Linux).
    /// Returns `Ok(true)` if any mapped button/axis/trigger state changed.
    ///
    /// # Errors
    /// Returns an `io::Error` on disconnect (`ENODEV`) or fatal read error.
    pub fn poll(&mut self) -> io::Result<bool> {
        const EVENT_SIZE: usize = 24;
        let mut buf = [0_u8; EVENT_SIZE * 64];
        let mut changed = false;
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "evdev EOF")),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for chunk in buf[..n].as_chunks::<EVENT_SIZE>().0 {
                let ev_type = u16::from_le_bytes([chunk[16], chunk[17]]);
                let code = u16::from_le_bytes([chunk[18], chunk[19]]);
                let value = i32::from_le_bytes([chunk[20], chunk[21], chunk[22], chunk[23]]);
                changed |= self.state.apply_event(ev_type, code, value);
            }
        }
        Ok(changed)
    }
}

impl Drop for LinuxEvdevInput {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = set_grab(&self.file, false);
        }
    }
}

#[allow(unsafe_code)]
fn set_grab(file: &fs::File, enable: bool) -> io::Result<()> {
    let val: libc::c_int = i32::from(enable);
    // SAFETY: `file` is a valid evdev fd; Linux `EVIOCGRAB` expects the flag integer directly
    // (0 to ungrab, non-zero to grab), not a pointer.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB, val) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn query_abs_range(file: &fs::File, axis: u16) -> Option<(AbsAxisRange, i32)> {
    let mut info = InputAbsInfo::default();
    let req = EVIOCGABS_BASE + libc::c_ulong::from(axis);
    // SAFETY: `file` is a valid evdev fd and `info` matches Linux `struct input_absinfo` (24 B).
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), req, &raw mut info) };
    if rc == 0 && info.maximum > info.minimum {
        Some((
            AbsAxisRange {
                min: info.minimum,
                max: info.maximum,
                flat: info.flat.max(0),
            },
            info.value,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_sticks_triggers_dpad_and_buttons() {
        let mut st = EvdevState::default();
        st.set_axis_range(
            ABS_Z,
            AbsAxisRange {
                min: 0,
                max: 1023,
                flat: 0,
            },
        );
        assert!(st.apply_event(EV_ABS, ABS_X, 50)); // inside flat=128
        assert_eq!(st.snapshot().lx, 128);
        assert!(st.apply_event(EV_ABS, ABS_X, 32767));
        assert_eq!(st.snapshot().lx, 255);
        assert!(st.apply_event(EV_ABS, ABS_Y, -32768));
        assert_eq!(st.snapshot().ly, 0);
        assert!(st.apply_event(EV_ABS, ABS_Z, 512));
        assert!((127..=128).contains(&st.snapshot().l2));
        assert!(st.apply_event(EV_ABS, ABS_HAT0X, -1));
        assert!(st.apply_event(EV_ABS, ABS_HAT0Y, 1));
        assert_eq!(st.snapshot().hat, 5); // SW
        assert!(st.apply_event(EV_KEY, BTN_SOUTH, 1));
        assert!(st.apply_event(EV_KEY, BTN_EAST, 1));
        assert!(st.apply_event(EV_KEY, BTN_X, 1));
        assert!(st.apply_event(EV_KEY, BTN_Y, 1));
        assert!(st.apply_event(EV_KEY, BTN_START, 1));
        assert!(st.snapshot().cross);
        assert!(st.snapshot().circle);
        assert!(st.snapshot().square);
        assert!(st.snapshot().triangle);
        assert!(st.snapshot().options);
        assert!(!st.apply_event(EV_KEY, 0x199, 1));
    }

    #[test]
    fn btn_dpad_tracks_independent_directions_and_stick_center_rounds_to_128() {
        let range = AbsAxisRange {
            min: -32768,
            max: 32767,
            flat: 0,
        };
        assert_eq!(range.normalize_stick(0), 128);
        assert_eq!(range.normalize_stick(-32768), 0);
        assert_eq!(range.normalize_stick(32767), 255);

        let mut st = EvdevState::default();
        assert_eq!(st.snapshot().hat, 8);

        // Press Up -> North (0)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_UP, 1));
        assert_eq!(st.snapshot().hat, 0);

        // Press Down while Up is still held -> cancels to Neutral (8)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_DOWN, 1));
        assert_eq!(st.snapshot().hat, 8);

        // Release Up while Down is still held -> South (4), NOT zeroed!
        assert!(st.apply_event(EV_KEY, BTN_DPAD_UP, 0));
        assert_eq!(st.snapshot().hat, 4);

        // Diagonal South-West while Down + Left held -> SW (5)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_LEFT, 1));
        assert_eq!(st.snapshot().hat, 5);

        // Press Right while Left is held -> cancels X to South (4)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_RIGHT, 1));
        assert_eq!(st.snapshot().hat, 4);

        // Release Left while Right + Down held -> South-East (3)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_LEFT, 0));
        assert_eq!(st.snapshot().hat, 3);

        // Release Down + Right -> Neutral (8)
        assert!(st.apply_event(EV_KEY, BTN_DPAD_DOWN, 0));
        assert!(st.apply_event(EV_KEY, BTN_DPAD_RIGHT, 0));
        assert_eq!(st.snapshot().hat, 8);
    }
}
