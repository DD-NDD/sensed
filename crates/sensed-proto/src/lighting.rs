//! Flydigi V3 lighting RAM slot 4 (`0xA3` / `0xA4`) codec.

use crate::checksum::{crc16_ccitt, crc32_ieee};
use crate::flydigi_v3::{
    CMD_RAM_READ, CMD_RAM_WRITE, FRAME_LEN, RAM_LIGHTING_ID, REPORT_LEN, build_command,
    locate_frame,
};
use sensed_core::RgbColor;

/// Maximum accepted RAM payload length (`4 KiB`).
pub const RAM_MAX_LEN: usize = 4096;
/// Byte chunk size for RAM read/write commands.
pub const RAM_CHUNK_SIZE: usize = 16;

const MAGIC: [u8; 4] = *b"LGHT";
const VERSION: u16 = 2;
const HEADER_LEN: usize = 12;
const ENVELOPE_LEN: usize = 4;

/// Lighting mode identifier inside a decoded RAM-4 payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightingMode {
    /// LEDs off.
    Off,
    /// Solid single color.
    Solid,
    /// Breathing effect.
    Breathing,
    /// Gradient cycle.
    Gradient,
    /// Streaming effect.
    Streaming,
    /// Factory default animation.
    Default,
}

/// Decoded lighting header metadata preserved for safe backup/restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightingConfig {
    /// Active lighting mode.
    pub mode: LightingMode,
    /// Stored brightness percentage (`0..=100`).
    pub brightness: Option<u8>,
    /// Whether vibration-linked lighting is enabled.
    pub vibration_linked: bool,
}

/// Metadata reply returned for a RAM info request (`0xA3`, sub-mode `1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamInfo {
    /// Protocol status byte (`0` = OK).
    pub status: u8,
    /// RAM slot identifier.
    pub ram_id: u8,
    /// Total RAM payload size in bytes.
    pub length: u16,
    /// IEEE CRC-32 over the full payload.
    pub crc32: u32,
}

/// One RAM block returned for a read chunk request (`0xA3`, sub-mode `0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamBlock {
    /// Protocol status byte (`0` = OK).
    pub status: u8,
    /// RAM slot identifier.
    pub ram_id: u8,
    /// Block index (`0..=255`).
    pub index: u8,
    /// Returned chunk bytes.
    pub data: Vec<u8>,
}

/// Commit reply returned for `0xA4` sub-mode `2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamCommit {
    /// Protocol status byte (`0` = OK).
    pub status: u8,
    /// Committed payload size in bytes.
    pub length: u16,
    /// Committed IEEE CRC-32.
    pub crc32: u32,
}

fn sum16(bytes: &[u8]) -> u16 {
    bytes
        .iter()
        .fold(0_u16, |acc, &b| acc.wrapping_add(u16::from(b)))
}

/// Builds a solid-color RAM-4 binary envelope matching the device's `LGHT` v2 layout.
#[must_use]
pub fn build_solid_lighting_ram(color: RgbColor, brightness: u8, vibration: bool) -> Vec<u8> {
    let data = [
        1_u8,
        color.r,
        color.g,
        color.b,
        brightness.min(100),
        u8::from(vibration),
    ];
    let mut bin = Vec::with_capacity(HEADER_LEN + data.len() + 2);
    bin.extend_from_slice(&MAGIC);
    bin.extend_from_slice(&VERSION.to_le_bytes());
    let data_len = u32::try_from(data.len()).unwrap_or(6);
    bin.extend_from_slice(&data_len.to_le_bytes());
    let hdr_sum = sum16(&bin);
    bin.extend_from_slice(&hdr_sum.to_le_bytes());
    bin.extend_from_slice(&data);
    bin.extend_from_slice(&sum16(&data).to_le_bytes());

    let total_len = u16::try_from(bin.len() + ENVELOPE_LEN).unwrap_or(0);
    let mut ram = Vec::with_capacity(bin.len() + ENVELOPE_LEN);
    ram.extend_from_slice(&total_len.to_le_bytes());
    ram.extend_from_slice(&crc16_ccitt(&bin).to_le_bytes());
    ram.extend_from_slice(&bin);
    ram
}

/// Validates and decodes a RAM-4 `LGHT` envelope.
#[must_use]
pub fn parse_lighting_ram(ram: &[u8]) -> Option<LightingConfig> {
    if ram.len() < ENVELOPE_LEN + HEADER_LEN + 2 {
        return None;
    }
    let declared_len = usize::from(u16::from_le_bytes([ram[0], ram[1]]));
    if declared_len != ram.len() {
        return None;
    }
    let declared_crc = u16::from_le_bytes([ram[2], ram[3]]);
    let bin = &ram[ENVELOPE_LEN..];
    if declared_crc != crc16_ccitt(bin) || bin[..4] != MAGIC {
        return None;
    }
    if u16::from_le_bytes([bin[10], bin[11]]) != sum16(&bin[..10]) {
        return None;
    }
    let size = usize::try_from(u32::from_le_bytes([bin[6], bin[7], bin[8], bin[9]])).ok()?;
    if size == 0 || bin.len() < HEADER_LEN + size + 2 {
        return None;
    }
    let data = &bin[HEADER_LEN..HEADER_LEN + size];
    let data_sum = u16::from_le_bytes([bin[HEADER_LEN + size], bin[HEADER_LEN + size + 1]]);
    if data_sum != sum16(data) {
        return None;
    }
    let (mode, brightness, next) = match data[0] {
        0 => (LightingMode::Off, None, 1),
        1 if data.len() >= 5 => (LightingMode::Solid, Some(data[4]), 5),
        2 if data.len() >= 4 => {
            let end = 4 + usize::from(data[3]) * 3;
            if end > data.len() {
                return None;
            }
            (LightingMode::Breathing, Some(data[1]), end)
        }
        3 if data.len() >= 4 => {
            let end = 4 + usize::from(data[3]) * 3;
            if end > data.len() {
                return None;
            }
            (LightingMode::Gradient, Some(data[1]), end)
        }
        4 if data.len() >= 3 => (LightingMode::Streaming, Some(data[1]), 3),
        5 if data.len() >= 3 => (LightingMode::Default, Some(data[1]), 3),
        _ => return None,
    };
    let vibration_linked = next < data.len() && (data[next] & 1) != 0;
    Some(LightingConfig {
        mode,
        brightness,
        vibration_linked,
    })
}

/// Builds a `0xA3` RAM info request packet.
#[must_use]
pub fn build_ram_info_request(ram_id: u8) -> [u8; REPORT_LEN] {
    build_command(CMD_RAM_READ, &[1, ram_id])
}

/// Builds a `0xA3` RAM block read packet.
#[must_use]
pub fn build_ram_read_request(ram_id: u8, index: u8) -> [u8; REPORT_LEN] {
    let chunk = u8::try_from(RAM_CHUNK_SIZE).unwrap_or(16);
    build_command(CMD_RAM_READ, &[0, ram_id, index, chunk])
}

/// Builds a `0xA4` RAM write begin packet.
#[must_use]
pub fn build_ram_write_begin(ram_id: u8, length: u16, crc: u32) -> [u8; REPORT_LEN] {
    let mut payload = [0_u8; 8];
    payload[0] = 0;
    payload[1] = ram_id;
    payload[2..4].copy_from_slice(&length.to_le_bytes());
    payload[4..8].copy_from_slice(&crc.to_le_bytes());
    build_command(CMD_RAM_WRITE, &payload)
}

/// Builds a `0xA4` RAM write chunk packet (max 23 bytes payload per packet).
#[must_use]
pub fn build_ram_write_chunk(offset: u16, data: &[u8]) -> [u8; REPORT_LEN] {
    let n = data.len().min(23);
    let mut payload = [0_u8; 27];
    payload[0] = 1;
    payload[1..3].copy_from_slice(&offset.to_le_bytes());
    payload[3] = u8::try_from(n).unwrap_or(0);
    payload[4..4 + n].copy_from_slice(&data[..n]);
    build_command(CMD_RAM_WRITE, &payload[..4 + n])
}

/// Builds a `0xA4` RAM write commit packet.
#[must_use]
pub fn build_ram_write_commit(length: u16, crc: u32) -> [u8; REPORT_LEN] {
    let mut payload = [0_u8; 7];
    payload[0] = 2;
    payload[1..3].copy_from_slice(&length.to_le_bytes());
    payload[3..7].copy_from_slice(&crc.to_le_bytes());
    build_command(CMD_RAM_WRITE, &payload)
}

/// Builds a `0xA4` RAM write abort packet.
#[must_use]
pub fn build_ram_write_abort() -> [u8; REPORT_LEN] {
    build_command(CMD_RAM_WRITE, &[3])
}

/// Computes the CRC-32 for a lighting RAM payload.
#[must_use]
pub fn ram_crc32(data: &[u8]) -> u32 {
    crc32_ieee(data)
}

/// Extracts the payload bytes (`frame[3..31]`) from a valid RAM reply frame.
#[must_use]
pub fn ram_reply_payload(report: &[u8], command: u8, mode: u8) -> Option<[u8; 28]> {
    let frame = locate_frame(report)?;
    if frame[2] != command || frame[3] != mode {
        return None;
    }
    if frame[31] != crate::flydigi_v3::frame_checksum(frame) {
        return None;
    }
    frame[3..FRAME_LEN - 1].try_into().ok()
}

/// Parses a `RamInfo` reply payload.
#[must_use]
pub fn parse_ram_info(payload: &[u8; 28]) -> RamInfo {
    RamInfo {
        status: payload[1],
        ram_id: payload[2],
        length: u16::from_le_bytes([payload[4], payload[5]]),
        crc32: u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]),
    }
}

/// Parses a `RamBlock` reply payload.
#[must_use]
pub fn parse_ram_block(payload: &[u8; 28]) -> RamBlock {
    let size = usize::from(payload[7]).min(payload.len() - 8);
    RamBlock {
        status: payload[1],
        ram_id: payload[2],
        index: payload[6],
        data: payload[8..8 + size].to_vec(),
    }
}

/// Parses a `RamCommit` reply payload.
#[must_use]
pub fn parse_ram_commit(payload: &[u8; 28]) -> RamCommit {
    RamCommit {
        status: payload[1],
        length: u16::from_le_bytes([payload[4], payload[5]]),
        crc32: u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]),
    }
}

/// Helper returning the default lighting RAM slot ID (`4`).
#[must_use]
pub const fn default_lighting_ram_id() -> u8 {
    RAM_LIGHTING_ID
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_ram_roundtrip_and_corruption_check() {
        let ram = build_solid_lighting_ram(
            RgbColor {
                r: 0x10,
                g: 0x20,
                b: 0x30,
            },
            75,
            true,
        );
        let parsed = parse_lighting_ram(&ram).expect("valid RAM");
        assert_eq!(parsed.mode, LightingMode::Solid);
        assert_eq!(parsed.brightness, Some(75));
        assert!(parsed.vibration_linked);

        let mut bad = ram.clone();
        if let Some(last) = bad.last_mut() {
            *last ^= 0x01;
        }
        assert!(parse_lighting_ram(&bad).is_none());
    }
}
