//! Shared domain types and hardware/extension traits for `sensed`.
//!
//! All types in this crate are pure Rust with zero OS dependencies so protocol
//! codecs, DSP stages, and future controller drivers (e.g. Apex 4/5/6/7) can be
//! unit-tested deterministically without attached hardware.

#![forbid(unsafe_code)]

/// Physical trigger side on a gamepad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerSide {
    /// Left trigger (L2 / LT).
    Left,
    /// Right trigger (R2 / RT).
    Right,
}

/// Routing selector for single-channel realtime trigger frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerRoute {
    /// Route samples to the left trigger only.
    Left = 0,
    /// Route samples to the right trigger only.
    Right = 1,
    /// Route identical or mixed samples to both triggers.
    Both = 2,
    /// Mute trigger actuator output.
    #[default]
    Mute = 3,
}

impl TriggerRoute {
    /// Returns the opposite single trigger side, if `self` targets one side.
    #[must_use]
    pub const fn other(self) -> Option<Self> {
        match self {
            Self::Left => Some(Self::Right),
            Self::Right => Some(Self::Left),
            Self::Both | Self::Mute => None,
        }
    }

    /// Returns `true` when routing targets exactly one physical trigger.
    #[must_use]
    pub const fn is_single_side(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// RGB lightbar color payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RgbColor {
    /// Red channel (`0..=255`).
    pub r: u8,
    /// Green channel (`0..=255`).
    pub g: u8,
    /// Blue channel (`0..=255`).
    pub b: u8,
}

/// Controller battery reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargingState {
    /// Running on battery power.
    Discharging,
    /// Connected to power and actively charging.
    Charging,
    /// Connected to power and fully charged.
    Full,
}

/// Parsed battery state reported by a controller driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryState {
    /// Estimated charge level in `0..=100`.
    pub percent: u8,
    /// Current power/charging state.
    pub state: ChargingState,
}

/// Normalized motion sensor sample aligned to `DualSense` axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MotionSample {
    /// Angular velocity X axis.
    pub gyro_x: i16,
    /// Angular velocity Y axis.
    pub gyro_y: i16,
    /// Angular velocity Z axis.
    pub gyro_z: i16,
    /// Linear acceleration X axis.
    pub accel_x: i16,
    /// Linear acceleration Y axis.
    pub accel_y: i16,
    /// Linear acceleration Z axis.
    pub accel_z: i16,
}

/// One 8 ms block of 2 kHz haptic waveform samples (16 samples @ 0.5 ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HapticBlock2k {
    /// Monotonic sequence number assigned by the audio extractor.
    pub sequence: u32,
    /// Left grip PCM samples (`-32768..=32767`).
    pub left: [i16; 16],
    /// Right grip PCM samples (`-32768..=32767`).
    pub right: [i16; 16],
}

/// One 4 ms half-frame of realtime motor samples (8 subframes @ 0.5 ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MotorSubframe {
    /// Signed trigger drive sample (`-128..=127`).
    pub trigger: i8,
    /// Signed left grip drive sample (`-128..=127`).
    pub left_grip: i8,
    /// Signed right grip drive sample (`-128..=127`).
    pub right_grip: i8,
}

/// One realtime 4 ms output block (`250 pkt/s` at 2 kHz).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MotorFrame {
    /// Eight sequential subframes.
    pub subframes: [MotorSubframe; 8],
    /// Active trigger route for this frame.
    pub route: TriggerRoute,
    /// Enable trigger actuator drive.
    pub enable_trigger: bool,
    /// Enable grip actuator drive.
    pub enable_grips: bool,
}

/// Capabilities advertised by a physical controller driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct DeviceCapabilities {
    /// Supports realtime grip voice-coil/linear haptics.
    pub grip_haptics: bool,
    /// Supports realtime trigger voice-coil haptics.
    pub trigger_haptics: bool,
    /// Supports hardware IMU telemetry (gyro + accelerometer).
    pub imu: bool,
    /// Supports host-writable RGB lighting.
    pub rgb_lightbar: bool,
    /// Supports battery telemetry reporting.
    pub battery: bool,
}

/// Identification metadata returned when a driver probes a controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverInfo {
    /// Short driver identifier (e.g. `"flydigi-apex6-pro"`).
    pub driver_id: &'static str,
    /// Human-readable controller name.
    pub model: String,
    /// Connection mode label (e.g. `"wired"` or `"wireless"`).
    pub connection: &'static str,
    /// Driver-reported capability flags.
    pub capabilities: DeviceCapabilities,
    /// Initial battery reading, if reported by the hardware.
    pub battery: Option<BatteryState>,
    /// Main MCU firmware version word, if reported by the hardware.
    pub firmware_main: Option<u16>,
}

/// Future-proof abstraction implemented by each hardware backend driver.
///
/// v1 implements only Flydigi APEX 6 Pro (`k6`). Future generations (e.g.
/// Apex 4, Apex 5, Apex 7) plug in by implementing this trait in a separate
/// driver crate without modifying core DSP, `DualSense` emulation, or profiles.
pub trait ControllerDriver {
    /// Error type produced by transport operations.
    type Error;

    /// Returns static identification and capability metadata.
    fn info(&self) -> &DriverInfo;

    /// Enables or disables realtime motor streaming on the device.
    ///
    /// # Errors
    /// Returns `Self::Error` if the transport rejects or fails the command.
    fn set_haptics_enabled(&mut self, enabled: bool) -> Result<(), Self::Error>;

    /// Sends one 4 ms realtime motor frame.
    ///
    /// # Errors
    /// Returns `Self::Error` if the transport write fails.
    fn write_motor_frame(&mut self, frame: &MotorFrame) -> Result<(), Self::Error>;

    /// Requests a non-blocking battery/info refresh if supported.
    ///
    /// # Errors
    /// Returns `Self::Error` if the transport write fails.
    fn poll_battery(&mut self) -> Result<Option<BatteryState>, Self::Error> {
        Ok(self.info().battery)
    }

    /// Applies an RGB lightbar color if supported.
    ///
    /// # Errors
    /// Returns `Self::Error` if the lighting write fails.
    fn set_lightbar(&mut self, _color: RgbColor) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Extension trait for transforming raw IMU readings (e.g. calibration/filtering).
pub trait MotionProcessor {
    /// Processes a single motion sample.
    fn process(&mut self, sample: MotionSample) -> MotionSample;
}

/// Extension trait mapping IMU motion to right-stick aim deltas (optional future feature).
pub trait StickMapper {
    /// Returns `(dx, dy)` right-stick delta in `i16` counts for the given motion sample.
    fn map_to_stick(&mut self, sample: MotionSample, aim_active: bool) -> (i16, i16);
}

/// No-op motion processor used in default passthrough mode.
#[derive(Debug, Default, Clone, Copy)]
pub struct PassthroughMotion;

impl MotionProcessor for PassthroughMotion {
    fn process(&mut self, sample: MotionSample) -> MotionSample {
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_route_helpers() {
        assert_eq!(TriggerRoute::Left.other(), Some(TriggerRoute::Right));
        assert_eq!(TriggerRoute::Right.other(), Some(TriggerRoute::Left));
        assert_eq!(TriggerRoute::Both.other(), None);
        assert_eq!(TriggerRoute::Mute.other(), None);
        assert!(TriggerRoute::Left.is_single_side());
        assert!(!TriggerRoute::Both.is_single_side());
    }

    #[test]
    fn passthrough_motion_preserves_sample() {
        let mut p = PassthroughMotion;
        let sample = MotionSample {
            gyro_x: -42,
            gyro_y: 120,
            gyro_z: 7,
            accel_x: 10,
            accel_y: -20,
            accel_z: 1000,
        };
        assert_eq!(p.process(sample), sample);
    }
}
