//! Original USB HID Report Descriptor for a `DualSense`-compatible USB gamepad.
//!
//! Authored from scratch using public *USB HID 1.11* and *USB HID Usage Tables 1.4*
//! definitions solely for interoperability with Linux `hid-playstation` and games.

/// Report ID for standard 64-byte USB gamepad input reports.
pub const REPORT_ID_INPUT: u8 = 0x01;
/// Report ID for 48-byte USB output reports (rumble, triggers, LEDs).
pub const REPORT_ID_OUTPUT: u8 = 0x02;
/// Feature Report ID for IMU calibration data.
pub const FEATURE_ID_CALIBRATION: u8 = 0x05;
/// Feature Report ID for firmware timestamp/status info.
pub const FEATURE_ID_FIRMWARE: u8 = 0x08;
/// Feature Report ID for controller pairing MAC address.
pub const FEATURE_ID_PAIRING: u8 = 0x09;
/// Feature Report ID for build version metadata.
pub const FEATURE_ID_VERSION: u8 = 0x20;

/// Minimal clean-room HID Report Descriptor declaring USB Input `0x01` (64 B),
/// Output `0x02` (48 B), and Feature reports `0x05`/`0x08`/`0x09`/`0x20`.
pub const HID_REPORT_DESCRIPTOR: &[u8] = &[
    // Generic Desktop: Game Pad
    0x05,
    0x01, // Usage Page (Generic Desktop)
    0x09,
    0x05, // Usage (Game Pad)
    0xA1,
    0x01, // Collection (Application)
    // --- Input Report 0x01 (63 payload bytes + 1 byte report ID = 64 bytes) ---
    0x85,
    REPORT_ID_INPUT,
    0x09,
    0x30, // X (LX)
    0x09,
    0x31, // Y (LY)
    0x09,
    0x32, // Z (RX)
    0x09,
    0x35, // Rz (RY)
    0x09,
    0x33, // Rx (L2 analog)
    0x09,
    0x34, // Ry (R2 analog)
    0x15,
    0x00, // Logical Minimum (0)
    0x26,
    0xFF,
    0x00, // Logical Maximum (255)
    0x75,
    0x08, // Report Size (8)
    0x95,
    0x06, // Report Count (6)
    0x81,
    0x02, // Input (Data,Var,Abs)
    // Byte 7: vendor sequence counter
    0x06,
    0x00,
    0xFF, // Usage Page (Vendor Defined)
    0x09,
    0x20, // Vendor Usage
    0x75,
    0x08,
    0x95,
    0x01,
    0x81,
    0x02,
    // Byte 8 low nibble: 4-bit hat switch (0..7, 8 = neutral)
    0x05,
    0x01, // Usage Page (Generic Desktop)
    0x09,
    0x39, // Hat switch
    0x15,
    0x00,
    0x25,
    0x07, // Logical Maximum (7)
    0x35,
    0x00, // Physical Minimum (0)
    0x46,
    0x3B,
    0x01, // Physical Maximum (315)
    0x75,
    0x04,
    0x95,
    0x01,
    0x81,
    0x42, // Input (Data,Var,Abs,Null)
    // Reset Physical Min/Max so (0, 315) does not leak onto Buttons/Output/Features.
    0x35,
    0x00, // Physical Minimum (0)
    0x45,
    0x00, // Physical Maximum (0)
    // Byte 8 high nibble + Byte 9 + Byte 10 bits 0..2: 15 gamepad buttons (incl. Mute)
    0x05,
    0x09, // Usage Page (Button)
    0x19,
    0x01, // Usage Minimum (1)
    0x29,
    0x0F, // Usage Maximum (15)
    0x15,
    0x00,
    0x25,
    0x01,
    0x75,
    0x01,
    0x95,
    0x0F,
    0x81,
    0x02, // Input (Data,Var,Abs)
    // Byte 10 bits 3..7: 5 bits padding for exact byte alignment
    0x75,
    0x05,
    0x95,
    0x01,
    0x81,
    0x03, // Input (Const,Var,Abs)
    // Bytes 11..63: 53 remaining payload bytes (IMU, timestamp, touch, status)
    0x06,
    0x00,
    0xFF, // Usage Page (Vendor Defined)
    0x09,
    0x20, // Vendor Usage
    0x15,
    0x00,
    0x26,
    0xFF,
    0x00,
    0x75,
    0x08,
    0x95,
    0x35, // 53 bytes (4 + 2 + 1 + 3 + 53 = 63 payload bytes)
    0x81,
    0x02, // Input (Data,Var,Abs)
    // --- Output Report 0x02 (47 payload bytes + 1 byte report ID = 48 bytes) ---
    0x85,
    REPORT_ID_OUTPUT,
    0x09,
    0x21, // Vendor Usage
    0x75,
    0x08,
    0x95,
    0x2F, // 47 payload bytes
    0x91,
    0x02, // Output (Data,Var,Abs)
    // --- Feature Reports 0x05 (41 B), 0x08 (48 B), 0x09 (20 B), 0x20 (64 B) ---
    0x85,
    FEATURE_ID_CALIBRATION,
    0x09,
    0x33,
    0x75,
    0x08,
    0x95,
    0x28, // 40 payload bytes
    0xB1,
    0x02,
    0x85,
    FEATURE_ID_FIRMWARE,
    0x09,
    0x34,
    0x75,
    0x08,
    0x95,
    0x2F, // 47 payload bytes
    0xB1,
    0x02,
    0x85,
    FEATURE_ID_PAIRING,
    0x09,
    0x35,
    0x75,
    0x08,
    0x95,
    0x13, // 19 payload bytes
    0xB1,
    0x02,
    0x85,
    FEATURE_ID_VERSION,
    0x09,
    0x36,
    0x75,
    0x08,
    0x95,
    0x3F, // 63 payload bytes
    0xB1,
    0x02,
    0xC0, // End Collection
];

/// Builds a neutral clean-room Feature Report `0x05` (IMU calibration, non-zero ranges).
#[must_use]
pub fn build_calibration_feature() -> [u8; 41] {
    let mut r = [0_u8; 41];
    r[0] = FEATURE_ID_CALIBRATION;
    // Biases (pitch/yaw/roll) at bytes 1..=6 remain 0.
    // Gyro interleaved (plus, minus) pairs per axis: pitch [7, 9], yaw [11, 13], roll [15, 17].
    for offset in [7, 11, 15] {
        r[offset..offset + 2].copy_from_slice(&16384_i16.to_le_bytes());
        r[offset + 2..offset + 4].copy_from_slice(&(-16384_i16).to_le_bytes());
    }
    // Gyro speed plus/minus (deg/s) at bytes 19..=22.
    r[19..21].copy_from_slice(&1000_i16.to_le_bytes());
    r[21..23].copy_from_slice(&1000_i16.to_le_bytes());
    // Accel plus/minus (counts/g) for X/Y/Z at bytes 23..=34.
    for offset in [23, 27, 31] {
        r[offset..offset + 2].copy_from_slice(&10000_i16.to_le_bytes());
        r[offset + 2..offset + 4].copy_from_slice(&(-10000_i16).to_le_bytes());
    }
    r
}

/// Builds a clean-room Feature Report `0x09` containing a synthetic locally-administered MAC.
#[must_use]
pub fn build_pairing_feature(mac: [u8; 6]) -> [u8; 20] {
    let mut r = [0_u8; 20];
    r[0] = FEATURE_ID_PAIRING;
    r[1..7].copy_from_slice(&mac);
    r
}

/// Builds a clean-room Feature Report `0x08` (firmware timestamp/status metadata).
#[must_use]
pub fn build_firmware_feature() -> [u8; 48] {
    let mut r = [0_u8; 48];
    r[0] = FEATURE_ID_FIRMWARE;
    r
}

/// Builds a clean-room Feature Report `0x20` identifying `sensed` without third-party strings.
#[must_use]
pub fn build_version_feature() -> [u8; 64] {
    let mut r = [0_u8; 64];
    r[0] = FEATURE_ID_VERSION;
    let tag = b"sensed-0.1.0-cleanroom";
    r[1..=tag.len()].copy_from_slice(tag);
    r[24..28].copy_from_slice(&0x0001_0000_u32.to_le_bytes());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_and_features_have_expected_lengths() {
        assert_eq!(HID_REPORT_DESCRIPTOR.first(), Some(&0x05));
        assert_eq!(HID_REPORT_DESCRIPTOR.last(), Some(&0xC0));
        let cal = build_calibration_feature();
        assert_eq!(cal[0], FEATURE_ID_CALIBRATION);
        // Verify non-zero gyro, speed & accel spans prevent div-by-zero in kernel parser.
        for offset in [7, 11, 15] {
            let plus = i16::from_le_bytes([cal[offset], cal[offset + 1]]);
            let minus = i16::from_le_bytes([cal[offset + 2], cal[offset + 3]]);
            assert!(
                i32::from(plus) - i32::from(minus) > 0,
                "gyro span at offset {offset} must be positive"
            );
        }
        let speed_plus = i16::from_le_bytes([cal[19], cal[20]]);
        let speed_minus = i16::from_le_bytes([cal[21], cal[22]]);
        assert!(i32::from(speed_plus) + i32::from(speed_minus) > 0);
        for offset in [23, 27, 31] {
            let acc_plus = i16::from_le_bytes([cal[offset], cal[offset + 1]]);
            let acc_minus = i16::from_le_bytes([cal[offset + 2], cal[offset + 3]]);
            assert!(
                i32::from(acc_plus) - i32::from(acc_minus) > 0,
                "accel span at offset {offset} must be positive"
            );
        }
        assert_eq!(build_firmware_feature()[0], FEATURE_ID_FIRMWARE);
        assert_eq!(build_pairing_feature([1, 2, 3, 4, 5, 2])[6], 2);
        assert_eq!(build_version_feature()[0], FEATURE_ID_VERSION);
    }
}
