//! Flydigi V3 wire protocol codec for APEX 6 Pro (`k6`, `DeviceType 0x96`).

use sensed_core::{BatteryState, ChargingState, MotionSample, MotorFrame, TriggerRoute};

/// USB vendor ID for Flydigi APEX 6 Pro.
pub const VENDOR_ID: u16 = 0x37D7;
/// USB product ID shared by wired and 2.4 GHz dongle.
pub const PRODUCT_ID: u16 = 0x2502;
/// Vendor HID usage page for command/haptics transport.
pub const VENDOR_USAGE_PAGE: u16 = 0xFFA0;
/// `DeviceType` identifier for APEX 6 Pro (`k6`).
pub const DEVICE_TYPE_APEX6_PRO: u8 = 0x96;

/// Leading protocol framing magic bytes.
pub const MAGIC_0: u8 = 0x5A;
/// Second protocol framing magic byte.
pub const MAGIC_1: u8 = 0xA5;

/// Frame size excluding the leading HID report ID (`0x00`).
pub const FRAME_LEN: usize = 32;
/// Full wire report size on Linux `hidraw` (includes report ID `0x00`).
pub const REPORT_LEN: usize = 33;

/// Capability bit: grip voice-coil haptics.
pub const FEATURE_GRIP_HAPTICS: u8 = 0x80;
/// Capability bit: trigger voice-coil haptics.
pub const FEATURE_TRIGGER_HAPTICS: u8 = 0x10;
/// Capability bit: hardware IMU streaming.
pub const FEATURE_IMU: u8 = 0x01;

/// Query device info (type, connection, battery, firmware, features).
pub const CMD_GET_INFO: u8 = 0x01;
/// Read transport routing status.
pub const CMD_READ_TRANSPORT: u8 = 0x10;
/// Enable or disable raw IMU data routing.
pub const CMD_SET_TRANSPORT: u8 = 0x11;
/// Motor routing / trigger side enable.
pub const CMD_MOTOR_ROUTE: u8 = 0x53;
/// Realtime 8-subframe motor streaming packet.
pub const CMD_REALTIME_MOTOR: u8 = 0x57;
/// RAM block read command (lighting config uses RAM ID 4).
pub const CMD_RAM_READ: u8 = 0xA3;
/// RAM block write command.
pub const CMD_RAM_WRITE: u8 = 0xA4;
/// Continuous operator/IMU telemetry report.
pub const CMD_OPERATOR_DATA: u8 = 0xEF;

/// Lighting RAM slot identifier.
pub const RAM_LIGHTING_ID: u8 = 4;

/// Decoded controller identity from a `0x01` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Hardware model byte (`0x96` for APEX 6 Pro).
    pub device_type: u8,
    /// Connection mode byte (`0` wired, non-zero wireless).
    pub connection_mode: u8,
    /// Raw capability bitmask (`0x9F` observed on APEX 6 Pro).
    pub features: u8,
    /// Battery reading (`0..=10` when present).
    pub battery: Option<BatteryState>,
    /// Main MCU firmware version (big-endian word).
    pub firmware_main: u16,
}

/// Computes the trailing 8-bit modular checksum for a 32-byte protocol frame.
#[must_use]
pub fn frame_checksum(frame: &[u8; FRAME_LEN]) -> u8 {
    frame[2..31]
        .iter()
        .fold(0_u8, |acc, &b| acc.wrapping_add(b))
}

/// Strips optional leading `0x00` report ID and returns a reference to the 32-byte frame.
#[must_use]
pub fn locate_frame(report: &[u8]) -> Option<&[u8; FRAME_LEN]> {
    if report.len() >= REPORT_LEN
        && report[0] == 0x00
        && report[1] == MAGIC_0
        && report[2] == MAGIC_1
    {
        return report[1..=FRAME_LEN].try_into().ok();
    }
    if report.len() >= FRAME_LEN && report[0] == MAGIC_0 && report[1] == MAGIC_1 {
        return report[..FRAME_LEN].try_into().ok();
    }
    None
}

/// Builds a 33-byte command packet with header, payload, and checksum.
#[must_use]
pub fn build_command(command: u8, payload: &[u8]) -> [u8; REPORT_LEN] {
    let mut frame = [0_u8; FRAME_LEN];
    frame[0] = MAGIC_0;
    frame[1] = MAGIC_1;
    frame[2] = command;
    let payload_len = payload.len().min(27);
    frame[3] = u8::try_from(payload_len.saturating_add(2)).unwrap_or(2);
    frame[4..4 + payload_len].copy_from_slice(&payload[..payload_len]);
    frame[31] = frame_checksum(&frame);

    let mut wire = [0_u8; REPORT_LEN];
    wire[1..].copy_from_slice(&frame);
    wire
}

/// Builds a `0x01` device-info query packet.
#[must_use]
pub fn build_get_info() -> [u8; REPORT_LEN] {
    build_command(CMD_GET_INFO, &[])
}

/// Builds a `0x10` transport status query packet.
#[must_use]
pub fn build_read_transport() -> [u8; REPORT_LEN] {
    build_command(CMD_READ_TRANSPORT, &[])
}

/// Builds a `0x11` command enabling or disabling raw IMU operator reports (`0xEF`).
#[must_use]
pub fn build_set_raw_routing(enable: bool) -> [u8; REPORT_LEN] {
    build_command(
        CMD_SET_TRANSPORT,
        &[0xFF, u8::from(enable), 0xFF, 0xFF, 0xFF],
    )
}

/// Encodes a zero-allocation 33-byte `0x57` realtime motor packet.
#[must_use]
pub fn build_realtime_motor(frame: &MotorFrame, interpolate: bool) -> [u8; REPORT_LEN] {
    let mut payload = [0_u8; 25];
    let mut ctrl = frame.route as u8 & 0x03;
    if frame.enable_trigger {
        ctrl |= 0x04;
    }
    if frame.enable_grips {
        ctrl |= 0x08 | 0x10;
    }
    if interpolate {
        ctrl |= 0x80;
    }
    payload[0] = ctrl;
    for (idx, sub) in frame.subframes.iter().enumerate() {
        let base = 1 + idx * 3;
        payload[base] = sub.trigger.wrapping_add(i8::MIN).cast_unsigned();
        payload[base + 1] = sub.left_grip.wrapping_add(i8::MIN).cast_unsigned();
        payload[base + 2] = sub.right_grip.wrapping_add(i8::MIN).cast_unsigned();
    }
    build_command(CMD_REALTIME_MOTOR, &payload)
}

/// Builds the two `0x53` packets to enable trigger and grip realtime routing.
#[must_use]
pub fn build_motor_enable(realtime_grips: bool) -> [[u8; REPORT_LEN]; 2] {
    let triggers = [0x01, 0x02, 0x03, 0x00, 0x40];
    let grips = if realtime_grips {
        [0x01, 0x12, 0x02, 0x40, 0x00]
    } else {
        [0x01, 0x12, 0x01, 0x00, 0x00]
    };
    [
        build_command(CMD_MOTOR_ROUTE, &triggers),
        build_command(CMD_MOTOR_ROUTE, &grips),
    ]
}

/// Builds the two `0x53` packets to disable trigger and grip realtime routing.
#[must_use]
pub fn build_motor_disable() -> [[u8; REPORT_LEN]; 2] {
    let triggers = [0x00, 0x02, 0x03];
    let grips = [0x00, 0x12, 0x02];
    [
        build_command(CMD_MOTOR_ROUTE, &triggers),
        build_command(CMD_MOTOR_ROUTE, &grips),
    ]
}

/// Builds a `0x53` packet enabling/disabling one or both trigger sides.
#[must_use]
pub fn build_trigger_enable(side: TriggerRoute, enable: bool) -> [u8; REPORT_LEN] {
    let side_byte = match side {
        TriggerRoute::Left => 0x01,
        TriggerRoute::Right => 0x02,
        TriggerRoute::Both | TriggerRoute::Mute => 0x03,
    };
    build_command(CMD_MOTOR_ROUTE, &[u8::from(enable), 0x02, side_byte])
}

/// Parses a `0x01` reply into [`DeviceInfo`] after verifying framing and checksum.
#[must_use]
pub fn parse_device_info(report: &[u8]) -> Option<DeviceInfo> {
    let frame = locate_frame(report)?;
    if frame[2] != CMD_GET_INFO || frame[31] != frame_checksum(frame) || frame[3] == 0 {
        return None;
    }
    let raw_bat = frame[11];
    let level = raw_bat & 0x0F;
    let charge_raw = (raw_bat >> 4) & 0x0F;
    let battery = if level <= 10 && (level != 0 || charge_raw != 0) {
        let state = match charge_raw {
            1 => ChargingState::Charging,
            2 => ChargingState::Full,
            _ => ChargingState::Discharging,
        };
        let percent = if state == ChargingState::Full {
            100
        } else {
            (level * 10).max(10)
        };
        Some(BatteryState { percent, state })
    } else {
        None
    };
    let firmware_main = u16::from_be_bytes([frame[15], frame[16]]);
    Some(DeviceInfo {
        device_type: frame[5],
        connection_mode: frame[6],
        features: frame[29],
        battery,
        firmware_main,
    })
}

/// Decodes raw IMU data from a `0xEF` operator report and aligns axes to `DualSense` conventions.
#[must_use]
pub fn parse_operator_motion(report: &[u8]) -> Option<MotionSample> {
    let frame = locate_frame(report)?;
    if frame[2] != CMD_OPERATOR_DATA || frame[31] != frame_checksum(frame) {
        return None;
    }
    let le = |offset: usize| i16::from_le_bytes([frame[offset], frame[offset + 1]]);
    let gx = le(17);
    let gy = le(19);
    let gz = le(21);
    let ax = le(23);
    let ay = le(25);
    let az = le(27);
    let scale_accel = |v: i16, sign: i64| -> i16 {
        let scaled = i64::from(v) * sign * 1051 / 500;
        i16::try_from(scaled.clamp(i64::from(i16::MIN), i64::from(i16::MAX))).unwrap_or(0)
    };
    Some(MotionSample {
        gyro_x: gy,
        gyro_y: gx.saturating_neg(),
        gyro_z: gz.saturating_neg(),
        accel_x: scale_accel(ax, 1),
        accel_y: scale_accel(az, 1),
        accel_z: scale_accel(ay, -1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sensed_core::MotorSubframe;

    #[test]
    fn get_info_packet_and_parse_roundtrip() {
        let req = build_get_info();
        assert_eq!(req[0], 0x00);
        assert_eq!(req[1], MAGIC_0);
        assert_eq!(req[2], MAGIC_1);
        assert_eq!(req[3], CMD_GET_INFO);
        assert_eq!(req[4], 2);

        let mut reply = [0_u8; REPORT_LEN];
        reply[1] = MAGIC_0;
        reply[2] = MAGIC_1;
        reply[3] = CMD_GET_INFO;
        reply[4] = 1;
        reply[6] = DEVICE_TYPE_APEX6_PRO;
        reply[12] = 0x17; // charging, level 7 (70%)
        reply[16] = 0x09;
        reply[17] = 0x06;
        reply[30] = 0x9F;
        let frame: [u8; FRAME_LEN] = reply[1..].try_into().expect("slice len");
        reply[32] = frame_checksum(&frame);

        let info = parse_device_info(&reply).expect("valid reply");
        assert_eq!(info.device_type, DEVICE_TYPE_APEX6_PRO);
        assert_eq!(info.features, 0x9F);
        assert_eq!(info.firmware_main, 0x0906);
        assert_eq!(
            info.battery,
            Some(BatteryState {
                percent: 70,
                state: ChargingState::Charging
            })
        );
    }

    #[test]
    fn realtime_motor_encoding_uses_offset_binary() {
        let mut mf = MotorFrame {
            route: TriggerRoute::Right,
            enable_trigger: true,
            enable_grips: true,
            subframes: [MotorSubframe::default(); 8],
        };
        mf.subframes[0] = MotorSubframe {
            trigger: -128,
            left_grip: 0,
            right_grip: 127,
        };
        let wire = build_realtime_motor(&mf, true);
        assert_eq!(wire[3], CMD_REALTIME_MOTOR);
        assert_eq!(wire[5], 0x9D);
        assert_eq!(wire[6], 0x00);
        assert_eq!(wire[7], 0x80);
        assert_eq!(wire[8], 0xFF);
        let frame: [u8; FRAME_LEN] = wire[1..].try_into().expect("slice len");
        assert_eq!(wire[32], frame_checksum(&frame));
    }

    #[test]
    fn operator_motion_decodes_and_rejects_bad_checksum() {
        let mut wire = [0_u8; REPORT_LEN];
        wire[1] = MAGIC_0;
        wire[2] = MAGIC_1;
        wire[3] = CMD_OPERATOR_DATA;
        wire[18..20].copy_from_slice(&10_i16.to_le_bytes());
        wire[20..22].copy_from_slice(&(-20_i16).to_le_bytes());
        wire[24..26].copy_from_slice(&1000_i16.to_le_bytes());
        let frame: [u8; FRAME_LEN] = wire[1..].try_into().expect("slice len");
        wire[32] = frame_checksum(&frame);

        let sample = parse_operator_motion(&wire).expect("valid IMU");
        assert_eq!(sample.gyro_x, -20);
        assert_eq!(sample.gyro_y, -10);
        assert_eq!(sample.accel_x, 2102);

        wire[32] ^= 0x01;
        assert!(parse_operator_motion(&wire).is_none());
    }
}
