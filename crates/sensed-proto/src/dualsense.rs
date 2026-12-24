//! Clean-room Sony `DualSense` USB Output Report `0x02` parser.
//!
//! Field offsets follow publicly documented `DualSense` USB report layouts
//! solely for interoperability.

use sensed_core::{BatteryState, ChargingState, MotionSample, RgbColor};

/// USB Report ID for 64-byte `DualSense` input reports.
pub const REPORT_ID_INPUT: u8 = 0x01;

/// USB vendor ID for Sony Interactive Entertainment.
pub const SONY_VID: u16 = 0x054C;
/// USB product ID for `DualSense` Wireless Controller.
pub const DUALSENSE_PID: u16 = 0x0CE6;
/// USB Output Report ID carrying rumble, adaptive triggers, and LEDs.
pub const REPORT_ID_OUTPUT: u8 = 0x02;

/// `valid_flag0` bit: classic rumble motors.
pub const FLAG0_RUMBLE: u8 = 0x01;
/// `valid_flag0` bit: haptics select.
pub const FLAG0_HAPTICS_SELECT: u8 = 0x02;
/// `valid_flag0` bit: right trigger effect block (`bytes 11..=21`).
pub const FLAG0_RIGHT_TRIGGER: u8 = 0x04;
/// `valid_flag0` bit: left trigger effect block (`bytes 22..=32`).
pub const FLAG0_LEFT_TRIGGER: u8 = 0x08;

/// `valid_flag1` bit: lightbar RGB color (`bytes 45..=47`).
pub const FLAG1_LIGHTBAR: u8 = 0x04;

/// `valid_flag2` (`byte 39`) bit: lightbar setup control.
pub const FLAG2_LIGHTBAR_SETUP: u8 = 0x02;
/// `valid_flag2` (`byte 39`) bit: improved rumble mode (`compatible_vibration2`).
pub const FLAG2_RUMBLE_V2: u8 = 0x04;

/// Parsed fields extracted from one `DualSense` USB Output Report `0x02`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutputReport {
    /// `valid_flag0` (`report[1]`).
    pub flag0: u8,
    /// `valid_flag1` (`report[2]`).
    pub flag1: u8,
    /// `valid_flag2` (`report[39]`).
    pub flag2: u8,
    /// Right/high-frequency classic rumble (`report[3]`).
    pub rumble_high: u8,
    /// Left/low-frequency classic rumble (`report[4]`).
    pub rumble_low: u8,
    /// Right adaptive trigger raw effect block (`report[11..=21]`).
    pub right_trigger: Option<[u8; 11]>,
    /// Left adaptive trigger raw effect block (`report[22..=32]`).
    pub left_trigger: Option<[u8; 11]>,
    /// Requested RGB lightbar color (`report[45..=47]`).
    pub lightbar: Option<RgbColor>,
}

impl OutputReport {
    /// Returns `true` when this `0x02` report carries valid classic rumble or haptics flags.
    #[must_use]
    pub const fn has_rumble(&self) -> bool {
        (self.flag0 & (FLAG0_RUMBLE | FLAG0_HAPTICS_SELECT)) != 0
            || (self.flag2 & FLAG2_RUMBLE_V2) != 0
    }
}

/// Parses a `DualSense` USB Output Report `0x02` (`>= 48` bytes).
#[must_use]
pub fn parse_output_report(report: &[u8]) -> Option<OutputReport> {
    if report.len() < 48 || report[0] != REPORT_ID_OUTPUT {
        return None;
    }
    let flag0 = report[1];
    let flag1 = report[2];
    let flag2 = report[39];
    let right_trigger = if (flag0 & FLAG0_RIGHT_TRIGGER) != 0 {
        report[11..22].try_into().ok()
    } else {
        None
    };
    let left_trigger = if (flag0 & FLAG0_LEFT_TRIGGER) != 0 {
        report[22..33].try_into().ok()
    } else {
        None
    };
    let lightbar = if (flag1 & FLAG1_LIGHTBAR) != 0 {
        Some(RgbColor {
            r: report[45],
            g: report[46],
            b: report[47],
        })
    } else {
        None
    };
    Some(OutputReport {
        flag0,
        flag1,
        flag2,
        rumble_high: report[3],
        rumble_low: report[4],
        right_trigger,
        left_trigger,
        lightbar,
    })
}

/// Complete gamepad input state encoded into a 64-byte `DualSense` USB Input Report `0x01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct DualSenseInputState {
    /// Left stick X (`0..=255`, center `128`).
    pub lx: u8,
    /// Left stick Y (`0..=255`, center `128`).
    pub ly: u8,
    /// Right stick X (`0..=255`, center `128`).
    pub rx: u8,
    /// Right stick Y (`0..=255`, center `128`).
    pub ry: u8,
    /// Left analog trigger L2 (`0..=255`).
    pub l2: u8,
    /// Right analog trigger R2 (`0..=255`).
    pub r2: u8,
    /// D-pad hat value (`0..=7` clockwise starting North, `8` = released).
    pub hat: u8,
    /// Face button Square (Xbox X).
    pub square: bool,
    /// Face button Cross (Xbox A).
    pub cross: bool,
    /// Face button Circle (Xbox B).
    pub circle: bool,
    /// Face button Triangle (Xbox Y).
    pub triangle: bool,
    /// Left bumper L1.
    pub l1: bool,
    /// Right bumper R1.
    pub r1: bool,
    /// Digital L2 button bit.
    pub l2_btn: bool,
    /// Digital R2 button bit.
    pub r2_btn: bool,
    /// Create/Share button (Xbox View/Select).
    pub create: bool,
    /// Options button (Xbox Menu/Start).
    pub options: bool,
    /// Left stick click L3.
    pub l3: bool,
    /// Right stick click R3.
    pub r3: bool,
    /// PS home button (Xbox Mode).
    pub ps: bool,
    /// Touchpad click button.
    pub touchpad: bool,
    /// Mic mute button.
    pub mute: bool,
    /// Optional IMU motion sample aligned to `DualSense` axes.
    pub motion: MotionSample,
    /// Optional battery status encoded into `status[0]`.
    pub battery: Option<BatteryState>,
}

impl Default for DualSenseInputState {
    fn default() -> Self {
        Self {
            lx: 128,
            ly: 128,
            rx: 128,
            ry: 128,
            l2: 0,
            r2: 0,
            hat: 8,
            square: false,
            cross: false,
            circle: false,
            triangle: false,
            l1: false,
            r1: false,
            l2_btn: false,
            r2_btn: false,
            create: false,
            options: false,
            l3: false,
            r3: false,
            ps: false,
            touchpad: false,
            mute: false,
            motion: MotionSample::default(),
            battery: None,
        }
    }
}

/// Converts signed D-pad axes `(-1..=1, -1..=1)` to a `DualSense` hat value (`0..=8`).
#[must_use]
pub const fn dpad_to_hat(dx: i32, dy: i32) -> u8 {
    match (dx.signum(), dy.signum()) {
        (0, -1) => 0,
        (1, -1) => 1,
        (1, 0) => 2,
        (1, 1) => 3,
        (0, 1) => 4,
        (-1, 1) => 5,
        (-1, 0) => 6,
        (-1, -1) => 7,
        _ => 8,
    }
}

/// Encodes [`DualSenseInputState`] into a 64-byte USB Input Report `0x01`.
#[must_use]
pub fn encode_input_report(
    state: &DualSenseInputState,
    seq: u8,
    sensor_timestamp: u32,
) -> [u8; 64] {
    let mut r = [0_u8; 64];
    r[0] = REPORT_ID_INPUT;
    r[1] = state.lx;
    r[2] = state.ly;
    r[3] = state.rx;
    r[4] = state.ry;
    r[5] = state.l2;
    r[6] = state.r2;
    r[7] = seq;

    let hat = if state.hat <= 7 { state.hat } else { 8 };
    r[8] = hat
        | (u8::from(state.square) << 4)
        | (u8::from(state.cross) << 5)
        | (u8::from(state.circle) << 6)
        | (u8::from(state.triangle) << 7);
    r[9] = u8::from(state.l1)
        | (u8::from(state.r1) << 1)
        | (u8::from(state.l2_btn || state.l2 > 20) << 2)
        | (u8::from(state.r2_btn || state.r2 > 20) << 3)
        | (u8::from(state.create) << 4)
        | (u8::from(state.options) << 5)
        | (u8::from(state.l3) << 6)
        | (u8::from(state.r3) << 7);
    r[10] = u8::from(state.ps) | (u8::from(state.touchpad) << 1) | (u8::from(state.mute) << 2);

    r[16..18].copy_from_slice(&state.motion.gyro_x.to_le_bytes());
    r[18..20].copy_from_slice(&state.motion.gyro_y.to_le_bytes());
    r[20..22].copy_from_slice(&state.motion.gyro_z.to_le_bytes());
    r[22..24].copy_from_slice(&state.motion.accel_x.to_le_bytes());
    r[24..26].copy_from_slice(&state.motion.accel_y.to_le_bytes());
    r[26..28].copy_from_slice(&state.motion.accel_z.to_le_bytes());
    r[28..32].copy_from_slice(&sensor_timestamp.to_le_bytes());

    // Two inactive touch points (bit 7 = 1 marks contact unpressed).
    r[33] = 0x80;
    r[37] = 0x80;

    if let Some(bat) = state.battery {
        let cap = (bat.percent / 10).min(10);
        let chg = match bat.state {
            ChargingState::Discharging => 0_u8,
            ChargingState::Charging => 1_u8,
            ChargingState::Full => 2_u8,
        };
        r[53] = cap | (chg << 4);
    } else {
        r[53] = 0x0A; // 100% discharging default when unknown
    }
    r
}

/// Returns `true` when the trigger effect is an early-zone continuous `0x21` Feedback effect
/// (commonly emitted while holding L2 to aim).
#[must_use]
pub fn is_early_zone_feedback(fx: &[u8; 11]) -> bool {
    fx[0] == 0x21 && (fx[1] & 0x3F) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trigger_rumble_and_lightbar() {
        let mut raw = [0_u8; 48];
        raw[0] = REPORT_ID_OUTPUT;
        raw[1] = FLAG0_RUMBLE | FLAG0_HAPTICS_SELECT | FLAG0_RIGHT_TRIGGER | FLAG0_LEFT_TRIGGER;
        raw[2] = FLAG1_LIGHTBAR;
        raw[3] = 90;
        raw[4] = 200;
        raw[11] = 0x25;
        raw[12] = 0x44;
        raw[22] = 0x21;
        raw[23] = 0xFF;
        raw[24] = 0x03;
        raw[39] = FLAG2_LIGHTBAR_SETUP;
        raw[45] = 0xFF;
        raw[46] = 0x20;
        raw[47] = 0x40;

        let parsed = parse_output_report(&raw).expect("valid report");
        assert_eq!(parsed.rumble_high, 90);
        assert_eq!(parsed.rumble_low, 200);
        assert_eq!(parsed.right_trigger.expect("rt")[0], 0x25);
        assert!(is_early_zone_feedback(&parsed.left_trigger.expect("lt")));
        assert_eq!(
            parsed.lightbar,
            Some(RgbColor {
                r: 0xFF,
                g: 0x20,
                b: 0x40
            })
        );
    }

    #[test]
    fn rejects_short_or_wrong_id() {
        assert!(parse_output_report(&[0x02; 10]).is_none());
        assert!(parse_output_report(&[0x01; 48]).is_none());
    }

    #[test]
    fn has_rumble_distinguishes_led_and_trigger_only_reports() {
        let mut led_only = [0_u8; 48];
        led_only[0] = REPORT_ID_OUTPUT;
        led_only[2] = FLAG1_LIGHTBAR;
        led_only[45] = 0x10;
        let parsed_led = parse_output_report(&led_only).expect("valid LED report");
        assert!(!parsed_led.has_rumble());

        let mut trigger_only = [0_u8; 48];
        trigger_only[0] = REPORT_ID_OUTPUT;
        trigger_only[1] = FLAG0_RIGHT_TRIGGER | FLAG0_LEFT_TRIGGER;
        let parsed_trig = parse_output_report(&trigger_only).expect("valid trigger report");
        assert!(!parsed_trig.has_rumble());

        let mut rumble_classic = [0_u8; 48];
        rumble_classic[0] = REPORT_ID_OUTPUT;
        rumble_classic[1] = FLAG0_RUMBLE;
        let parsed_rumble = parse_output_report(&rumble_classic).expect("valid rumble report");
        assert!(parsed_rumble.has_rumble());

        let mut haptics_select = [0_u8; 48];
        haptics_select[0] = REPORT_ID_OUTPUT;
        haptics_select[1] = FLAG0_HAPTICS_SELECT;
        let parsed_haptics = parse_output_report(&haptics_select).expect("valid haptics report");
        assert!(parsed_haptics.has_rumble());
    }

    #[test]
    fn encodes_input_report_axes_buttons_imu_and_battery() {
        let state = DualSenseInputState {
            lx: 10,
            ly: 250,
            rx: 128,
            ry: 64,
            l2: 200,
            r2: 50,
            hat: dpad_to_hat(1, -1),
            cross: true,
            r1: true,
            options: true,
            ps: true,
            motion: MotionSample {
                gyro_x: -123,
                gyro_y: 456,
                gyro_z: 789,
                accel_x: 100,
                accel_y: -200,
                accel_z: 9800,
            },
            battery: Some(BatteryState {
                percent: 70,
                state: ChargingState::Charging,
            }),
            ..DualSenseInputState::default()
        };
        let r = encode_input_report(&state, 42, 0x0102_0304);
        assert_eq!(r[0], REPORT_ID_INPUT);
        assert_eq!(&r[1..8], &[10, 250, 128, 64, 200, 50, 42]);
        assert_eq!(r[8], 1 | (1 << 5)); // NE hat + Cross
        assert_eq!(r[9], (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5)); // R1 + L2/R2 digital + Options
        assert_eq!(r[10], 1); // PS
        assert_eq!(i16::from_le_bytes([r[16], r[17]]), -123);
        assert_eq!(i16::from_le_bytes([r[26], r[27]]), 9800);
        assert_eq!(
            u32::from_le_bytes([r[28], r[29], r[30], r[31]]),
            0x0102_0304
        );
        assert_eq!(r[33], 0x80);
        assert_eq!(r[37], 0x80);
        assert_eq!(r[53], 7 | (1 << 4));
    }
}
