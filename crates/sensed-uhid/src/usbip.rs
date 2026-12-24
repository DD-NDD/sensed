//! Clean-room USB/IP v1.1.1 virtual wired `DualSense` (`0x054C:0x0CE6`) server.
//!
//! Speaks the public USB/IP v1.1.1 TCP protocol on `127.0.0.1:3240` so Windows
//! users can attach a genuine-looking composite USB `DualSense` via the signed
//! `usbip-win2` VHCI driver (no Test Mode, no Secure Boot bypass, pure MIT Rust):
//! - Interfaces `0`/`1` (optional): USB Audio Class 1.0, 4-channel 48 kHz `s16le`
//!   isochronous OUT endpoint (`0x01`) for native `DualSense` audio haptics.
//! - Interface `2` (or `0` in HID-only mode): USB HID (`0x84` IN / `0x03` OUT)
//!   with Feature reports `0x05`/`0x08`/`0x09`/`0x20`.

use crate::{UhidBackend, UhidEvent, build_feature_reply};
use sensed_proto::dualsense::{DUALSENSE_PID, SONY_VID};
use sensed_proto::hid_descriptor::HID_REPORT_DESCRIPTOR;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Default localhost USB/IP port (IANA registered).
pub const USBIP_DEFAULT_PORT: u16 = 3240;
/// Default exported bus ID for the virtual `DualSense`.
pub const USBIP_BUSID: &str = "1-1";
/// USB/IP protocol version `1.1.1`.
const USBIP_VERSION: u16 = 0x0111;

const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;

const USBIP_CMD_SUBMIT: u32 = 1;
const USBIP_CMD_UNLINK: u32 = 2;
const USBIP_RET_SUBMIT: u32 = 3;
const USBIP_RET_UNLINK: u32 = 4;

const USBIP_DIR_OUT: u32 = 0;
const USBIP_DIR_IN: u32 = 1;

const USB_SPEED_FULL: u32 = 2;
const USB_NO_ISO_PACKETS: u32 = 0xFFFF_FFFF;

const ERR_EPIPE: i32 = -32;
const ERR_ECONNRESET: i32 = -104;

/// USB Audio Class 1.0 Isochronous OUT endpoint (`0x01`, ep number `1`).
pub const EP_AUDIO_OUT: u32 = 1;
/// USB HID Interrupt OUT endpoint (`0x03`, ep number `3`).
pub const EP_HID_OUT: u32 = 3;
/// USB HID Interrupt IN endpoint (`0x84`, ep number `4`).
pub const EP_HID_IN: u32 = 4;

/// Standard USB Audio 4ch 48 kHz `s16le` frame size per 1 ms SOF (`48 * 4 * 2`).
pub const AUDIO_ISO_MAX_PACKET: u16 = 384;

const USB_DESC_DEVICE: u8 = 0x01;
const USB_DESC_CONFIG: u8 = 0x02;
const USB_DESC_STRING: u8 = 0x03;
const USB_DESC_INTERFACE: u8 = 0x04;
const USB_DESC_ENDPOINT: u8 = 0x05;
const USB_DESC_HID: u8 = 0x21;
const USB_DESC_HID_REPORT: u8 = 0x22;
const USB_DESC_CS_INTERFACE: u8 = 0x24;
const USB_DESC_CS_ENDPOINT: u8 = 0x25;

const REQ_GET_STATUS: u8 = 0x00;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_GET_CONFIGURATION: u8 = 0x08;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_GET_INTERFACE: u8 = 0x0A;
const REQ_SET_INTERFACE: u8 = 0x0B;

const HID_REQ_GET_REPORT: u8 = 0x01;
const HID_REQ_GET_IDLE: u8 = 0x02;
const HID_REQ_GET_PROTOCOL: u8 = 0x03;
const HID_REQ_SET_REPORT: u8 = 0x09;
const HID_REQ_SET_IDLE: u8 = 0x0A;
const HID_REQ_SET_PROTOCOL: u8 = 0x0B;

const UAC_SET_CUR: u8 = 0x01;
const UAC_GET_CUR: u8 = 0x81;
const UAC_GET_MIN: u8 = 0x82;
const UAC_GET_MAX: u8 = 0x83;
const UAC_GET_RES: u8 = 0x84;

/// Builds the 18-byte USB 2.0 Full-Speed Device Descriptor for `DualSense` (`0x054C:0x0CE6`).
#[must_use]
pub fn build_device_descriptor() -> [u8; 18] {
    let vid = SONY_VID.to_le_bytes();
    let pid = DUALSENSE_PID.to_le_bytes();
    [
        18, // bLength
        USB_DESC_DEVICE,
        0x00,
        0x02, // bcdUSB 2.00
        0x00, // bDeviceClass (defined per interface)
        0x00, // bDeviceSubClass
        0x00, // bDeviceProtocol
        64,   // bMaxPacketSize0
        vid[0],
        vid[1],
        pid[0],
        pid[1],
        0x00,
        0x01, // bcdDevice 1.00
        1,    // iManufacturer
        2,    // iProduct
        3,    // iSerialNumber
        1,    // bNumConfigurations
    ]
}

/// Callback receiving raw 4-channel 48 kHz `s16le` PCM bytes from the virtual audio endpoint.
pub type AudioSinkCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Builds the USB Configuration Descriptor (optional UAC 1.0 4ch 48 kHz + HID).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn build_config_descriptor(hid_report_len: usize, include_audio: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(160);
    let num_interfaces: u8 = if include_audio { 3 } else { 1 };
    let hid_if: u8 = if include_audio { 2 } else { 0 };

    // Configuration header (wTotalLength patched at end).
    buf.extend_from_slice(&[
        9,
        USB_DESC_CONFIG,
        0,
        0, // wTotalLength placeholder
        num_interfaces,
        1,    // bConfigurationValue
        0,    // iConfiguration
        0x80, // bmAttributes (bus-powered)
        250,  // bMaxPower (500 mA)
    ]);

    if include_audio {
        // Interface 0: UAC 1.0 Audio Control
        buf.extend_from_slice(&[
            9,
            USB_DESC_INTERFACE,
            0,
            0,
            0,
            0x01, // Audio
            0x01, // Audio Control
            0x00,
            0,
        ]);
        // AC Header (9) + Input Terminal (12) + Feature Unit (12) + Output Terminal (9) = 42
        let ac_total: u16 = 9 + 12 + 12 + 9;
        let ac_tl = ac_total.to_le_bytes();
        buf.extend_from_slice(&[
            9,
            USB_DESC_CS_INTERFACE,
            0x01, // HEADER
            0x00,
            0x01, // bcdADC 1.00
            ac_tl[0],
            ac_tl[1],
            1, // bInCollection
            1, // baInterfaceNr(0) = Streaming Interface 1
        ]);
        // Input Terminal (USB Streaming, 4ch FL/FR/RL/RR)
        buf.extend_from_slice(&[
            12,
            USB_DESC_CS_INTERFACE,
            0x02, // INPUT_TERMINAL
            1,    // bTerminalID
            0x01,
            0x01, // wTerminalType: USB Streaming
            0,    // bAssocTerminal
            4,    // bNrChannels
            0x33,
            0x00, // wChannelConfig: FL, FR, RL, RR
            0,    // iChannelNames
            0,    // iTerminal
        ]);
        // Feature Unit (master Mute + Volume control)
        buf.extend_from_slice(&[
            12,
            USB_DESC_CS_INTERFACE,
            0x06, // FEATURE_UNIT
            2,    // bUnitID
            1,    // bSourceID
            1,    // bControlSize
            0x03, // Master: Mute | Volume
            0x00, // Ch 1
            0x00, // Ch 2
            0x00, // Ch 3
            0x00, // Ch 4
            0,    // iFeature
        ]);
        // Output Terminal (Speaker)
        buf.extend_from_slice(&[
            9,
            USB_DESC_CS_INTERFACE,
            0x03, // OUTPUT_TERMINAL
            3,    // bTerminalID
            0x01,
            0x03, // wTerminalType: Speaker
            0,    // bAssocTerminal
            2,    // bSourceID
            0,    // iTerminal
        ]);

        // Interface 1 Alt 0: zero-bandwidth idle audio streaming
        buf.extend_from_slice(&[
            9,
            USB_DESC_INTERFACE,
            1,
            0,
            0,
            0x01, // Audio
            0x02, // Audio Streaming
            0x00,
            0,
        ]);
        // Interface 1 Alt 1: active 4ch 48 kHz s16le isochronous OUT
        buf.extend_from_slice(&[
            9,
            USB_DESC_INTERFACE,
            1,
            1,
            1,
            0x01, // Audio
            0x02, // Audio Streaming
            0x00,
            0,
        ]);
        // CS AS General
        buf.extend_from_slice(&[
            7,
            USB_DESC_CS_INTERFACE,
            0x01, // AS_GENERAL
            1,    // bTerminalLink
            1,    // bDelay
            0x01,
            0x00, // wFormatTag: PCM
        ]);
        // CS Format Type I (4ch, 16-bit, 48000 Hz)
        buf.extend_from_slice(&[
            11,
            USB_DESC_CS_INTERFACE,
            0x02, // FORMAT_TYPE
            0x01, // FORMAT_TYPE_I
            4,    // bNrChannels
            2,    // bSubframeSize
            16,   // bBitResolution
            1,    // bSamFreqType (1 discrete frequency)
            0x80,
            0xBB,
            0x00, // 48000 Hz LE24
        ]);
        // Standard Isochronous OUT Endpoint 0x01
        let max_pkt = AUDIO_ISO_MAX_PACKET.to_le_bytes();
        buf.extend_from_slice(&[
            9,
            USB_DESC_ENDPOINT,
            0x01, // EP 1 OUT
            0x09, // Isochronous | Adaptive
            max_pkt[0],
            max_pkt[1],
            1, // bInterval (1 ms)
            0, // bRefresh
            0, // bSynchAddress
        ]);
        // Class-specific Isochronous Endpoint
        buf.extend_from_slice(&[
            7,
            USB_DESC_CS_ENDPOINT,
            0x01, // EP_GENERAL
            0x00, // bmAttributes
            0,    // bLockDelayUnits
            0,
            0, // wLockDelay
        ]);
    }

    // HID Interface
    buf.extend_from_slice(&[
        9,
        USB_DESC_INTERFACE,
        hid_if,
        0,
        2,
        0x03, // HID
        0x00,
        0x00,
        0,
    ]);
    let rd_len = u16::try_from(hid_report_len).unwrap_or(0).to_le_bytes();
    buf.extend_from_slice(&[
        9,
        USB_DESC_HID,
        0x11,
        0x01, // bcdHID 1.11
        0x00, // bCountryCode
        1,    // bNumDescriptors
        USB_DESC_HID_REPORT,
        rd_len[0],
        rd_len[1],
    ]);
    // Interrupt IN EP 0x84 (64 B, 4 ms)
    buf.extend_from_slice(&[7, USB_DESC_ENDPOINT, 0x84, 0x03, 64, 0, 4]);
    // Interrupt OUT EP 0x03 (64 B, 4 ms)
    buf.extend_from_slice(&[7, USB_DESC_ENDPOINT, 0x03, 0x03, 64, 0, 4]);

    let total = u16::try_from(buf.len()).unwrap_or(0).to_le_bytes();
    buf[2] = total[0];
    buf[3] = total[1];
    buf
}

/// Builds a UTF-16LE USB String Descriptor for index `0..=3`.
#[must_use]
pub fn build_string_descriptor(index: u8, serial: &str) -> Option<Vec<u8>> {
    if index == 0 {
        // US English (0x0409)
        return Some(vec![4, USB_DESC_STRING, 0x09, 0x04]);
    }
    let text = match index {
        1 => "Sony Interactive Entertainment",
        2 => "DualSense Wireless Controller",
        3 => serial,
        _ => return None,
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    let len = (2 + units.len() * 2).min(254);
    let mut out = Vec::with_capacity(len);
    out.push(u8::try_from(len).unwrap_or(254));
    out.push(USB_DESC_STRING);
    for u in units.into_iter().take((len - 2) / 2) {
        out.extend_from_slice(&u.to_le_bytes());
    }
    Some(out)
}

/// Encodes the 312-byte big-endian `usb_device` struct required by USB/IP v1.1.1.
#[must_use]
pub fn encode_usbip_device_info(include_audio: bool) -> [u8; 312] {
    let mut out = [0_u8; 312];
    let path = b"/sys/devices/virtual/sensed/dualsense";
    out[..path.len()].copy_from_slice(path);
    let busid = USBIP_BUSID.as_bytes();
    out[256..256 + busid.len()].copy_from_slice(busid);
    out[288..292].copy_from_slice(&1_u32.to_be_bytes()); // busnum
    out[292..296].copy_from_slice(&1_u32.to_be_bytes()); // devnum
    out[296..300].copy_from_slice(&USB_SPEED_FULL.to_be_bytes());
    out[300..302].copy_from_slice(&SONY_VID.to_be_bytes());
    out[302..304].copy_from_slice(&DUALSENSE_PID.to_be_bytes());
    out[304..306].copy_from_slice(&0x0100_u16.to_be_bytes()); // bcdDevice
    out[306] = 0x00; // bDeviceClass
    out[307] = 0x00; // bDeviceSubClass
    out[308] = 0x00; // bDeviceProtocol
    out[309] = 1; // bConfigurationValue
    out[310] = 1; // bNumConfigurations
    out[311] = if include_audio { 3 } else { 1 };
    out
}

fn encode_interface_list(include_audio: bool) -> Vec<u8> {
    if include_audio {
        vec![
            0x01, 0x01, 0x00, 0x00, // Audio Control
            0x01, 0x02, 0x00, 0x00, // Audio Streaming
            0x03, 0x00, 0x00, 0x00, // HID
        ]
    } else {
        vec![0x03, 0x00, 0x00, 0x00] // HID
    }
}

struct PendingInUrb {
    seqnum: u32,
    devid: u32,
    ep: u32,
    max_len: usize,
}

struct SharedUsbipState {
    report_desc: Vec<u8>,
    mac: [u8; 6],
    serial: String,
    include_audio: bool,
    config_value: u8,
    audio_alt: u8,
    audio_muted: bool,
    audio_volume: i16,
    hid_idle: u8,
    hid_protocol: u8,
    attached: bool,
    input_queue: VecDeque<[u8; 64]>,
    pending_in: VecDeque<PendingInUrb>,
    events: VecDeque<UhidEvent>,
    audio_sink: Option<AudioSinkCallback>,
}

impl SharedUsbipState {
    fn serial_from_mac(mac: [u8; 6]) -> String {
        format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        )
    }

    #[allow(clippy::too_many_lines)]
    fn handle_control_transfer(
        &mut self,
        setup: [u8; 8],
        out_data: &[u8],
        max_len: usize,
    ) -> (i32, Vec<u8>) {
        let bm_req_type = setup[0];
        let b_request = setup[1];
        let w_value = u16::from_le_bytes([setup[2], setup[3]]);
        let w_index = u16::from_le_bytes([setup[4], setup[5]]);
        let is_in = (bm_req_type & 0x80) != 0;
        let req_kind = (bm_req_type >> 5) & 0x03;

        // Standard requests
        if req_kind == 0 {
            match (is_in, b_request) {
                (true, REQ_GET_DESCRIPTOR) => {
                    let desc_type = (w_value >> 8) as u8;
                    let desc_idx = (w_value & 0xFF) as u8;
                    let data = match desc_type {
                        USB_DESC_DEVICE => Some(build_device_descriptor().to_vec()),
                        USB_DESC_CONFIG => Some(build_config_descriptor(
                            self.report_desc.len(),
                            self.include_audio,
                        )),
                        USB_DESC_STRING => build_string_descriptor(desc_idx, &self.serial),
                        USB_DESC_HID_REPORT => Some(self.report_desc.clone()),
                        _ => None,
                    };
                    return match data {
                        Some(mut d) => {
                            d.truncate(max_len);
                            (0, d)
                        }
                        None => (ERR_EPIPE, Vec::new()),
                    };
                }
                (true, REQ_GET_STATUS) => return (0, vec![0, 0][..max_len.min(2)].to_vec()),
                (false, REQ_CLEAR_FEATURE) => return (0, Vec::new()),
                (true, REQ_GET_CONFIGURATION) => {
                    return (0, vec![self.config_value][..max_len.min(1)].to_vec());
                }
                (false, REQ_SET_CONFIGURATION) => {
                    self.config_value = (w_value & 0xFF) as u8;
                    self.events.push_back(UhidEvent::Started);
                    return (0, Vec::new());
                }
                (true, REQ_GET_INTERFACE) => {
                    let alt = if self.include_audio && w_index == 1 {
                        self.audio_alt
                    } else {
                        0
                    };
                    return (0, vec![alt][..max_len.min(1)].to_vec());
                }
                (false, REQ_SET_INTERFACE) => {
                    if self.include_audio && w_index == 1 {
                        self.audio_alt = (w_value & 0xFF) as u8;
                    }
                    return (0, Vec::new());
                }
                _ => return (ERR_EPIPE, Vec::new()),
            }
        }

        // Class requests (HID + UAC 1.0 Audio Control Feature Unit ID 2 on Interface 0)
        if req_kind == 1 {
            let recipient = bm_req_type & 0x1F;
            let hid_if = u16::from(if self.include_audio { 2_u8 } else { 0_u8 });
            if recipient == 0x01 && w_index == hid_if {
                match (is_in, b_request) {
                    (true, HID_REQ_GET_REPORT) => {
                        let report_type = (w_value >> 8) as u8;
                        let report_id = (w_value & 0xFF) as u8;
                        if report_type != 0x03 {
                            return (ERR_EPIPE, Vec::new());
                        }
                        return match build_feature_reply(report_id, self.mac) {
                            Some(mut r) => {
                                r.truncate(max_len);
                                (0, r)
                            }
                            None => (ERR_EPIPE, Vec::new()),
                        };
                    }
                    (false, HID_REQ_SET_REPORT) => {
                        let rtype = ((w_value >> 8) & 0xFF) as u8;
                        let report_num = (w_value & 0xFF) as u8;
                        if self.events.len() < 64 {
                            self.events.push_back(UhidEvent::SetReport {
                                id: 0,
                                report_num,
                                rtype,
                                data: out_data.to_vec(),
                            });
                        }
                        return (0, Vec::new());
                    }
                    (true, HID_REQ_GET_IDLE) => {
                        return (0, vec![self.hid_idle][..max_len.min(1)].to_vec());
                    }
                    (false, HID_REQ_SET_IDLE) => {
                        self.hid_idle = (w_value >> 8) as u8;
                        return (0, Vec::new());
                    }
                    (true, HID_REQ_GET_PROTOCOL) => {
                        return (0, vec![self.hid_protocol][..max_len.min(1)].to_vec());
                    }
                    (false, HID_REQ_SET_PROTOCOL) => {
                        self.hid_protocol = (w_value & 0xFF) as u8;
                        return (0, Vec::new());
                    }
                    _ => return (ERR_EPIPE, Vec::new()),
                }
            }
            // Only handle Feature Unit ID 2 on Audio Control Interface 0.
            // Endpoint class requests (e.g. UAC sample-rate SET_CUR `0x22, wIndex=0x0001`)
            // MUST NOT toggle mute state!
            if self.include_audio
                && recipient == 0x01
                && w_index.trailing_zeros() >= 8
                && (w_index >> 8) == 2
            {
                let cs = (w_value >> 8) as u8;
                if is_in {
                    let data: Vec<u8> = match (cs, b_request) {
                        (0x01, UAC_GET_CUR) => vec![u8::from(self.audio_muted)],
                        (0x02, UAC_GET_CUR) => self.audio_volume.to_le_bytes().to_vec(),
                        (0x02, UAC_GET_MIN) => (-12_800_i16).to_le_bytes().to_vec(), // -50 dB
                        (0x02, UAC_GET_MAX) => 0_i16.to_le_bytes().to_vec(),         // 0 dB (100%)
                        (0x02, UAC_GET_RES) => 256_i16.to_le_bytes().to_vec(),       // 1 dB step
                        _ => vec![0_u8; max_len.min(2)],
                    };
                    let n = data.len().min(max_len);
                    return (0, data[..n].to_vec());
                }
                if b_request == UAC_SET_CUR {
                    match cs {
                        0x01 if !out_data.is_empty() => self.audio_muted = out_data[0] != 0,
                        0x02 if out_data.len() >= 2 => {
                            self.audio_volume =
                                i16::from_le_bytes([out_data[0], out_data[1]]).clamp(-12_800, 0);
                        }
                        _ => {}
                    }
                }
                return (0, Vec::new());
            }
            // Return 48 kHz LE24 for UAC1 endpoint sampling-frequency GET_CUR (needed by Linux snd-usb-audio).
            if self.include_audio
                && recipient == 0x02
                && is_in
                && b_request == UAC_GET_CUR
                && (w_value >> 8) == 0x01
            {
                let rate = [0x80_u8, 0xBB, 0x00];
                return (0, rate[..max_len.min(3)].to_vec());
            }
            // Acknowledge other audio class requests (e.g. endpoint sample rate SET_CUR) safely.
            if is_in {
                return (0, vec![0_u8; max_len.min(3)]);
            }
            return (0, Vec::new());
        }

        (ERR_EPIPE, Vec::new())
    }
}

#[allow(clippy::too_many_arguments)]
fn write_ret_submit(
    stream: &mut TcpStream,
    seqnum: u32,
    devid: u32,
    ep: u32,
    direction: u32,
    status: i32,
    in_payload: &[u8],
    out_actual: u32,
    iso_descs: Option<&[[u8; 16]]>,
) -> io::Result<()> {
    let n_pkts = iso_descs.map_or(USB_NO_ISO_PACKETS, |d| u32::try_from(d.len()).unwrap_or(0));
    let mut hdr = [0_u8; 48];
    hdr[0..4].copy_from_slice(&USBIP_RET_SUBMIT.to_be_bytes());
    hdr[4..8].copy_from_slice(&seqnum.to_be_bytes());
    hdr[8..12].copy_from_slice(&devid.to_be_bytes());
    hdr[12..16].copy_from_slice(&direction.to_be_bytes());
    hdr[16..20].copy_from_slice(&ep.to_be_bytes());
    hdr[20..24].copy_from_slice(&status.to_be_bytes());
    let actual_len = if direction == USBIP_DIR_IN {
        u32::try_from(in_payload.len()).unwrap_or(0)
    } else {
        out_actual
    };
    hdr[24..28].copy_from_slice(&actual_len.to_be_bytes());
    hdr[32..36].copy_from_slice(&n_pkts.to_be_bytes());
    stream.write_all(&hdr)?;
    if direction == USBIP_DIR_IN && !in_payload.is_empty() {
        stream.write_all(in_payload)?;
    }
    if let Some(descs) = iso_descs {
        for d in descs {
            stream.write_all(d)?;
        }
    }
    Ok(())
}

fn write_ret_unlink(
    stream: &mut TcpStream,
    seqnum: u32,
    devid: u32,
    direction: u32,
    ep: u32,
    status: i32,
) -> io::Result<()> {
    let mut hdr = [0_u8; 48];
    hdr[0..4].copy_from_slice(&USBIP_RET_UNLINK.to_be_bytes());
    hdr[4..8].copy_from_slice(&seqnum.to_be_bytes());
    hdr[8..12].copy_from_slice(&devid.to_be_bytes());
    hdr[12..16].copy_from_slice(&direction.to_be_bytes());
    hdr[16..20].copy_from_slice(&ep.to_be_bytes());
    hdr[20..24].copy_from_slice(&status.to_be_bytes());
    stream.write_all(&hdr)
}

fn read_exact_or_timeout(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        match stream.read(&mut buf[off..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed")),
            Ok(n) => off += n,
            Err(e)
                if off == 0
                    && matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
            {
                return Ok(false);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn read_body_exact(
    stream: &mut TcpStream,
    buf: &mut [u8],
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    let mut off = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while off < buf.len() {
        if stop.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "usbip body timeout",
            ));
        }
        match stream.read(&mut buf[off..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed")),
            Ok(n) => off += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct PendingAudioRet {
    seqnum: u32,
    devid: u32,
    ep: u32,
    direction: u32,
    out_actual: u32,
    iso_descs: Vec<[u8; 16]>,
    due: std::time::Instant,
}

#[allow(clippy::too_many_lines)]
fn handle_client(
    mut stream: TcpStream,
    state: &Arc<Mutex<SharedUsbipState>>,
    stop: &Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    // Phase 1: OP_REQ_DEVLIST or OP_REQ_IMPORT
    let mut op_hdr = [0_u8; 8];
    while !stop.load(Ordering::Acquire) {
        match read_exact_or_timeout(&mut stream, &mut op_hdr) {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => return,
        }
    }
    if stop.load(Ordering::Acquire) {
        return;
    }
    let command = u16::from_be_bytes([op_hdr[2], op_hdr[3]]);
    match command {
        OP_REQ_DEVLIST => {
            let include_audio = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .include_audio;
            let mut rep = Vec::with_capacity(8 + 4 + 312 + 12);
            rep.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            rep.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
            rep.extend_from_slice(&0_u32.to_be_bytes()); // status OK
            rep.extend_from_slice(&1_u32.to_be_bytes()); // 1 device
            rep.extend_from_slice(&encode_usbip_device_info(include_audio));
            rep.extend_from_slice(&encode_interface_list(include_audio));
            let _ = stream.write_all(&rep);
            return;
        }
        OP_REQ_IMPORT => {
            let mut busid_raw = [0_u8; 32];
            if read_body_exact(&mut stream, &mut busid_raw, stop).is_err() {
                return;
            }
            let busid = std::str::from_utf8(&busid_raw)
                .unwrap_or("")
                .trim_end_matches('\0');
            let include_audio = {
                let mut st = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if busid != USBIP_BUSID {
                    let mut rep = [0_u8; 8];
                    rep[0..2].copy_from_slice(&USBIP_VERSION.to_be_bytes());
                    rep[2..4].copy_from_slice(&OP_REP_IMPORT.to_be_bytes());
                    rep[4..8].copy_from_slice(&1_u32.to_be_bytes()); // error
                    let _ = stream.write_all(&rep);
                    return;
                }
                st.attached = true;
                st.include_audio
            };
            let mut rep = Vec::with_capacity(8 + 312);
            rep.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            rep.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
            rep.extend_from_slice(&0_u32.to_be_bytes());
            rep.extend_from_slice(&encode_usbip_device_info(include_audio));
            if stream.write_all(&rep).is_err() {
                return;
            }
        }
        _ => return,
    }

    // Phase 2: Attached URB loop (reuses scratch buffers, never holds mutex across TCP writes).
    let mut hdr = [0_u8; 48];
    let mut out_payload: Vec<u8> = Vec::with_capacity(512);
    let mut iso_descs: Vec<[u8; 16]> = Vec::with_capacity(16);
    let mut pending_audio: VecDeque<PendingAudioRet> = VecDeque::with_capacity(8);
    let mut iso_next_due: Option<std::time::Instant> = None;
    while !stop.load(Ordering::Acquire) {
        let now = std::time::Instant::now();
        let mut write_err = false;
        while let Some(front) = pending_audio.front() {
            if front.due > now {
                break;
            }
            if let Some(a) = pending_audio.pop_front() {
                let iso_opt = if a.iso_descs.is_empty() {
                    None
                } else {
                    Some(a.iso_descs.as_slice())
                };
                if write_ret_submit(
                    &mut stream,
                    a.seqnum,
                    a.devid,
                    a.ep,
                    a.direction,
                    0,
                    &[],
                    a.out_actual,
                    iso_opt,
                )
                .is_err()
                {
                    write_err = true;
                    break;
                }
            }
        }
        if write_err {
            break;
        }
        let mut ready_in: Vec<(PendingInUrb, [u8; 64])> = Vec::new();
        {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !st.pending_in.is_empty() && !st.input_queue.is_empty() {
                if let (Some(u), Some(r)) = (st.pending_in.pop_front(), st.input_queue.pop_front())
                {
                    ready_in.push((u, r));
                }
            }
        }
        let mut write_err = false;
        for (urb, report) in ready_in {
            let n = report.len().min(urb.max_len);
            if write_ret_submit(
                &mut stream,
                urb.seqnum,
                urb.devid,
                urb.ep,
                USBIP_DIR_IN,
                0,
                &report[..n],
                0,
                None,
            )
            .is_err()
            {
                write_err = true;
                break;
            }
        }
        if write_err {
            break;
        }
        match read_exact_or_timeout(&mut stream, &mut hdr) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(_) => break,
        }
        let cmd = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let seqnum = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let devid = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let direction = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        let ep = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);

        match cmd {
            USBIP_CMD_UNLINK => {
                let unlink_seq = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
                let before_audio = pending_audio.len();
                pending_audio.retain(|u| u.seqnum != unlink_seq);
                let removed_audio = pending_audio.len() != before_audio;
                let removed = removed_audio || {
                    let mut st = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let before = st.pending_in.len();
                    st.pending_in.retain(|u| u.seqnum != unlink_seq);
                    st.pending_in.len() != before
                };
                let status = if removed { ERR_ECONNRESET } else { 0 };
                if write_ret_unlink(&mut stream, seqnum, devid, direction, ep, status).is_err() {
                    break;
                }
            }
            USBIP_CMD_SUBMIT => {
                let xfer_len = u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]) as usize;
                let n_pkts = u32::from_be_bytes([hdr[32], hdr[33], hdr[34], hdr[35]]);
                let setup: [u8; 8] = hdr[40..48].try_into().expect("8-byte setup");

                // Bound allocation against malformed frames.
                if xfer_len > 262_144 {
                    break;
                }
                if direction == USBIP_DIR_OUT && xfer_len > 0 {
                    out_payload.resize(xfer_len, 0);
                    if read_body_exact(&mut stream, &mut out_payload, stop).is_err() {
                        break;
                    }
                } else {
                    out_payload.clear();
                }
                let iso_count = if n_pkts > 0 && n_pkts != USB_NO_ISO_PACKETS {
                    if n_pkts > 256 {
                        break;
                    }
                    n_pkts as usize
                } else {
                    0
                };
                iso_descs.resize(iso_count, [0_u8; 16]);
                let mut bad_iso = false;
                for d in &mut iso_descs {
                    if read_body_exact(&mut stream, d, stop).is_err() {
                        bad_iso = true;
                        break;
                    }
                    d.copy_within(4..8, 8);
                    d[12..16].copy_from_slice(&0_i32.to_be_bytes());
                }
                if bad_iso {
                    break;
                }

                let out_actual = u32::try_from(out_payload.len()).unwrap_or(0);
                if ep == 0 {
                    let (status, in_data) = {
                        let mut st = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.handle_control_transfer(setup, &out_payload, xfer_len)
                    };
                    if write_ret_submit(
                        &mut stream,
                        seqnum,
                        devid,
                        ep,
                        direction,
                        status,
                        &in_data,
                        out_actual,
                        None,
                    )
                    .is_err()
                    {
                        break;
                    }
                } else if ep == EP_HID_IN && direction == USBIP_DIR_IN {
                    let maybe_report = {
                        let mut st = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(report) = st.input_queue.pop_front() {
                            Some(report)
                        } else {
                            if st.pending_in.len() >= 16 {
                                let _ = st.pending_in.pop_front();
                            }
                            st.pending_in.push_back(PendingInUrb {
                                seqnum,
                                devid,
                                ep,
                                max_len: xfer_len,
                            });
                            None
                        }
                    };
                    if let Some(report) = maybe_report {
                        let n = report.len().min(xfer_len);
                        if write_ret_submit(
                            &mut stream,
                            seqnum,
                            devid,
                            ep,
                            direction,
                            0,
                            &report[..n],
                            0,
                            None,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                } else if ep == EP_HID_OUT && direction == USBIP_DIR_OUT {
                    {
                        let mut st = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if st.events.len() < 64 {
                            st.events.push_back(UhidEvent::Output(out_payload.clone()));
                        }
                    }
                    if write_ret_submit(
                        &mut stream,
                        seqnum,
                        devid,
                        ep,
                        direction,
                        0,
                        &[],
                        out_actual,
                        None,
                    )
                    .is_err()
                    {
                        break;
                    }
                } else if ep == EP_AUDIO_OUT && direction == USBIP_DIR_OUT {
                    let sink = {
                        let st = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.audio_sink.clone()
                    };
                    if let Some(cb) = sink
                        && !out_payload.is_empty()
                    {
                        if iso_descs.is_empty() {
                            cb(&out_payload);
                        } else {
                            for d in &iso_descs {
                                let off = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as usize;
                                let len = u32::from_be_bytes([d[4], d[5], d[6], d[7]]) as usize;
                                if let Some(slice) = out_payload.get(off..off.saturating_add(len))
                                    && !slice.is_empty()
                                {
                                    cb(slice);
                                }
                            }
                        }
                    }
                    // Pace ISO OUT completions to real-time 48 kHz 4ch s16le (384 B/ms) so
                    // virtual host controllers (Linux vhci-hcd / usbip-win2) do not flood PCM.
                    let now_iso = std::time::Instant::now();
                    let min_base = now_iso
                        .checked_sub(Duration::from_millis(8))
                        .unwrap_or(now_iso);
                    let base = iso_next_due.unwrap_or(now_iso).max(min_base);
                    let dur_us = (u64::from(out_actual) * 1_000_000) / 384_000;
                    let due = base + Duration::from_micros(dur_us.max(500));
                    iso_next_due = Some(due);
                    if due <= now_iso || pending_audio.len() >= 8 {
                        let iso_opt = if iso_descs.is_empty() {
                            None
                        } else {
                            Some(iso_descs.as_slice())
                        };
                        if write_ret_submit(
                            &mut stream,
                            seqnum,
                            devid,
                            ep,
                            direction,
                            0,
                            &[],
                            out_actual,
                            iso_opt,
                        )
                        .is_err()
                        {
                            break;
                        }
                    } else {
                        pending_audio.push_back(PendingAudioRet {
                            seqnum,
                            devid,
                            ep,
                            direction,
                            out_actual,
                            iso_descs: iso_descs.clone(),
                            due,
                        });
                    }
                } else if write_ret_submit(
                    &mut stream,
                    seqnum,
                    devid,
                    ep,
                    direction,
                    ERR_EPIPE,
                    &[],
                    0,
                    None,
                )
                .is_err()
                {
                    break;
                }
            }
            _ => break,
        }
    }

    let mut st = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.attached = false;
    st.config_value = 0;
    st.audio_alt = 0;
    st.input_queue.clear();
    st.pending_in.clear();
    st.events.push_back(UhidEvent::Stopped);
}

/// Platform-agnostic USB/IP v1.1.1 virtual `DualSense` backend.
pub struct UsbipBackend {
    port: u16,
    state: Arc<Mutex<SharedUsbipState>>,
    stop: Arc<AtomicBool>,
    server_thread: Option<JoinHandle<()>>,
}

impl UsbipBackend {
    /// Starts the TCP USB/IP server on `127.0.0.1:<port>` (`0` selects an ephemeral port).
    ///
    /// # Errors
    /// Returns an `io::Error` if binding the local TCP port fails.
    pub fn start(
        port: u16,
        mac: [u8; 6],
        include_audio: bool,
        audio_sink: Option<AudioSinkCallback>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let bound_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let state = Arc::new(Mutex::new(SharedUsbipState {
            report_desc: HID_REPORT_DESCRIPTOR.to_vec(),
            mac,
            serial: SharedUsbipState::serial_from_mac(mac),
            include_audio,
            config_value: 0,
            audio_alt: 0,
            audio_muted: false,
            audio_volume: 0, // 0 dB = 100%
            hid_idle: 0,
            hid_protocol: 1,
            attached: false,
            input_queue: VecDeque::with_capacity(8),
            pending_in: VecDeque::with_capacity(8),
            events: VecDeque::with_capacity(32),
            audio_sink,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_clone = Arc::clone(&state);
        let stop_clone = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("sensed-usbip".to_owned())
            .spawn(move || {
                while !stop_clone.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => handle_client(stream, &st_clone, &stop_clone),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            port: bound_port,
            state,
            stop,
            server_thread: Some(handle),
        })
    }

    /// Returns the actual bound TCP port on `127.0.0.1`.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns `true` when a USB/IP client (e.g. `usbip-win2`) is currently attached.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attached
    }
}

impl UhidBackend for UsbipBackend {
    fn create_device(&mut self, _name: &str, descriptor: &[u8]) -> io::Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.report_desc = descriptor.to_vec();
        Ok(())
    }

    fn send_input(&mut self, report: &[u8; 64]) -> io::Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.input_queue.len() >= 4 {
            let _ = st.input_queue.pop_front();
        }
        st.input_queue.push_back(*report);
        Ok(())
    }

    fn reply_feature(&mut self, _id: u32, _data: &[u8]) -> io::Result<()> {
        // Feature GET_REPORT queries are answered synchronously on the USB/IP thread.
        Ok(())
    }

    fn poll_event(&mut self) -> io::Result<Option<UhidEvent>> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(st.events.pop_front())
    }
}

impl Drop for UsbipBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.server_thread.take() {
            let _ = h.join();
        }
    }
}

/// Locates `usbip.exe` (installed with `usbip-win2`) via `PATH` or default install folders.
#[must_use]
pub fn find_usbip_exe() -> Option<std::path::PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        let exe_name = if cfg!(windows) { "usbip.exe" } else { "usbip" };
        for dir in path_var.split(sep) {
            let cand = std::path::Path::new(dir).join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(windows)]
    {
        for root in [
            r"C:\Program Files\USBip",
            r"C:\Program Files\usbip-win2",
            r"C:\Program Files (x86)\USBip",
        ] {
            let cand = std::path::Path::new(root).join("usbip.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(unix)]
    {
        for path in ["/usr/bin/usbip", "/usr/sbin/usbip", "/sbin/usbip"] {
            let cand = std::path::Path::new(path);
            if cand.is_file() {
                return Some(cand.to_path_buf());
            }
        }
    }
    None
}

/// Invokes `usbip attach -r 127.0.0.1 -b 1-1` and returns the attached VHCI port if parsed.
///
/// # Errors
/// Returns an `io::Error` if `usbip` is missing or returns a non-zero exit status.
pub fn attach_local_usbip(port: u16, busid: &str) -> io::Result<Option<u32>> {
    let exe = find_usbip_exe().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "usbip.exe not found (install usbip-win2 first)",
        )
    })?;
    let run_cmd = |use_sudo: bool, args: &[String]| -> io::Result<std::process::Output> {
        let mut cmd = if use_sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&exe);
            c
        } else {
            Command::new(&exe)
        };
        cmd.args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.output()
    };
    let mut args = Vec::new();
    if port != USBIP_DEFAULT_PORT {
        args.push("--tcp-port".to_owned());
        args.push(port.to_string());
    }
    args.push("attach".to_owned());
    args.push("-r".to_owned());
    args.push("127.0.0.1".to_owned());
    args.push("-b".to_owned());
    args.push(busid.to_owned());

    #[cfg(unix)]
    let out = {
        let first = run_cmd(false, &args)?;
        if !first.status.success()
            && let Ok(sudo_out) = run_cmd(true, &args)
            && sudo_out.status.success()
        {
            sudo_out
        } else {
            first
        }
    };
    #[cfg(not(unix))]
    let out = run_cmd(false, &args)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        let vhci_port = stdout
            .split(|c: char| !c.is_ascii_digit())
            .rev()
            .find_map(|tok| tok.parse::<u32>().ok());
        Ok(vhci_port)
    } else {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        Err(io::Error::other(format!("usbip attach failed: {detail}")))
    }
}

/// Detaches a previously attached local USB/IP VHCI port (best-effort on shutdown).
///
/// # Errors
/// Returns an `io::Error` if `usbip` is missing or returns a non-zero exit status.
pub fn detach_local_usbip(vhci_port: u32) -> io::Result<()> {
    let exe = find_usbip_exe()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "usbip.exe not found"))?;
    let port_str = vhci_port.to_string();
    let run_cmd = |use_sudo: bool| -> io::Result<std::process::Output> {
        let mut cmd = if use_sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&exe);
            c
        } else {
            Command::new(&exe)
        };
        cmd.args(["detach", "-p", &port_str]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.output()
    };
    #[cfg(unix)]
    let out = {
        let first = run_cmd(false)?;
        if !first.status.success()
            && let Ok(sudo_out) = run_cmd(true)
            && sudo_out.status.success()
        {
            sudo_out
        } else {
            first
        }
    };
    #[cfg(not(unix))]
    let out = run_cmd(false)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "usbip detach failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sensed_proto::hid_descriptor::FEATURE_ID_CALIBRATION;
    use std::sync::atomic::AtomicUsize;

    fn walk_config_tlv(desc: &[u8]) -> usize {
        let mut off = 0;
        let mut count = 0;
        while off < desc.len() {
            let len = usize::from(desc[off]);
            assert!(len >= 2, "invalid descriptor length {len} at {off}");
            assert!(
                off + len <= desc.len(),
                "descriptor overflows buffer at {off}"
            );
            off += len;
            count += 1;
        }
        assert_eq!(off, desc.len());
        let declared = usize::from(u16::from_le_bytes([desc[2], desc[3]]));
        assert_eq!(declared, desc.len());
        count
    }

    #[test]
    fn descriptors_have_valid_tlv_layout_and_usbip_sizes() {
        let dev = build_device_descriptor();
        assert_eq!(dev.len(), 18);
        assert_eq!(u16::from_le_bytes([dev[8], dev[9]]), SONY_VID);
        assert_eq!(u16::from_le_bytes([dev[10], dev[11]]), DUALSENSE_PID);

        let cfg_audio = build_config_descriptor(HID_REPORT_DESCRIPTOR.len(), true);
        assert!(walk_config_tlv(&cfg_audio) >= 12);
        assert_eq!(cfg_audio[4], 3); // 2 audio + 1 HID interface

        let cfg_hid = build_config_descriptor(HID_REPORT_DESCRIPTOR.len(), false);
        assert_eq!(walk_config_tlv(&cfg_hid), 5);
        assert_eq!(cfg_hid[4], 1);

        let info = encode_usbip_device_info(true);
        assert_eq!(info.len(), 312);
        assert_eq!(u16::from_be_bytes([info[300], info[301]]), SONY_VID);
        assert_eq!(u16::from_be_bytes([info[302], info[303]]), DUALSENSE_PID);
        assert_eq!(info[311], 3);

        let s2 = build_string_descriptor(2, "02:53:45:4e:53:01").expect("product");
        assert_eq!(s2[1], USB_DESC_STRING);
        assert_eq!(usize::from(s2[0]), s2.len());
    }

    #[test]
    fn uac1_feature_unit_reports_unmuted_zero_db_default() {
        let mut st = SharedUsbipState {
            report_desc: HID_REPORT_DESCRIPTOR.to_vec(),
            mac: [0x02, 0x53, 0x45, 0x4E, 0x53, 0x01],
            serial: "02:53:45:4e:53:01".to_owned(),
            include_audio: true,
            config_value: 1,
            audio_alt: 0,
            audio_muted: false,
            audio_volume: 0,
            hid_idle: 0,
            hid_protocol: 1,
            attached: true,
            input_queue: VecDeque::new(),
            pending_in: VecDeque::new(),
            events: VecDeque::new(),
            audio_sink: None,
        };
        // GET_CUR Mute (cs=1, bRequest=0x81) on audio interface 0
        assert_eq!(
            st.handle_control_transfer([0xA1, 0x81, 0x00, 0x01, 0x00, 0x02, 1, 0], &[], 1),
            (0, vec![0])
        );
        // GET_CUR / GET_MAX Volume (cs=2) -> 0 dB (0x0000)
        assert_eq!(
            st.handle_control_transfer([0xA1, 0x81, 0x00, 0x02, 0x00, 0x02, 2, 0], &[], 2),
            (0, 0_i16.to_le_bytes().to_vec())
        );
        assert_eq!(
            st.handle_control_transfer([0xA1, 0x83, 0x00, 0x02, 0x00, 0x02, 2, 0], &[], 2),
            (0, 0_i16.to_le_bytes().to_vec())
        );
        // GET_MIN Volume -> -50 dB (-12800)
        assert_eq!(
            st.handle_control_transfer([0xA1, 0x82, 0x00, 0x02, 0x00, 0x02, 2, 0], &[], 2),
            (0, (-12_800_i16).to_le_bytes().to_vec())
        );
        // SET_CUR Mute = 1, then GET_CUR reflects it
        assert_eq!(
            st.handle_control_transfer([0x21, 0x01, 0x00, 0x01, 0x00, 0x02, 1, 0], &[1], 0),
            (0, Vec::new())
        );
        assert_eq!(
            st.handle_control_transfer([0xA1, 0x81, 0x00, 0x01, 0x00, 0x02, 1, 0], &[], 1),
            (0, vec![1])
        );
        // Endpoint SET_CUR sample-rate (bmRequestType=0x22, wIndex=0x0001) MUST NOT touch mute!
        st.audio_muted = false;
        assert_eq!(
            st.handle_control_transfer(
                [0x22, 0x01, 0x00, 0x01, 0x01, 0x00, 3, 0],
                &[0x80, 0xBB, 0x00],
                0
            ),
            (0, Vec::new())
        );
        assert!(!st.audio_muted);
        // Endpoint GET_CUR sample-rate (bmRequestType=0xA2, wIndex=0x0001) returns 48 kHz LE24.
        assert_eq!(
            st.handle_control_transfer([0xA2, 0x81, 0x00, 0x01, 0x01, 0x00, 3, 0], &[], 3),
            (0, vec![0x80, 0xBB, 0x00])
        );
        // GET_REPORT with Input type (0x01) must NOT return Feature 0x05.
        assert_eq!(
            st.handle_control_transfer(
                [0xA1, HID_REQ_GET_REPORT, 0x05, 0x01, 2, 0, 41, 0],
                &[],
                41
            )
            .0,
            ERR_EPIPE
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usbip_devlist_and_import_roundtrip_handles_hid_and_audio() {
        let audio_bytes = Arc::new(AtomicUsize::new(0));
        let audio_bytes_cb = Arc::clone(&audio_bytes);
        let mut backend = UsbipBackend::start(
            0,
            [0x02, 0x53, 0x45, 0x4E, 0x53, 0x01],
            true,
            Some(Arc::new(move |pcm| {
                audio_bytes_cb.fetch_add(pcm.len(), Ordering::Release);
            })),
        )
        .expect("start usbip");
        let port = backend.port();

        // 1. Query OP_REQ_DEVLIST
        let mut list_sock = TcpStream::connect(("127.0.0.1", port)).expect("connect list");
        list_sock
            .write_all(&[0x01, 0x11, 0x80, 0x05, 0, 0, 0, 0])
            .expect("send devlist");
        let mut list_rep = vec![0_u8; 8 + 4 + 312 + 12];
        list_sock.read_exact(&mut list_rep).expect("read devlist");
        assert_eq!(
            u16::from_be_bytes([list_rep[2], list_rep[3]]),
            OP_REP_DEVLIST
        );
        assert_eq!(
            u32::from_be_bytes([list_rep[8], list_rep[9], list_rep[10], list_rep[11]]),
            1
        );
        drop(list_sock);

        // 2. Attach via OP_REQ_IMPORT
        let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect import");
        let mut req = vec![0x01, 0x11, 0x80, 0x03, 0, 0, 0, 0];
        let mut busid = [0_u8; 32];
        busid[..3].copy_from_slice(b"1-1");
        req.extend_from_slice(&busid);
        sock.write_all(&req).expect("send import");
        let mut rep = vec![0_u8; 8 + 312];
        sock.read_exact(&mut rep).expect("read import");
        assert_eq!(u32::from_be_bytes([rep[4], rep[5], rep[6], rep[7]]), 0);

        // 3. Control GET_REPORT (Feature 0x05 calibration)
        let mut submit = [0_u8; 48];
        submit[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        submit[4..8].copy_from_slice(&1_u32.to_be_bytes());
        submit[12..16].copy_from_slice(&USBIP_DIR_IN.to_be_bytes());
        submit[24..28].copy_from_slice(&41_u32.to_be_bytes());
        submit[32..36].copy_from_slice(&USB_NO_ISO_PACKETS.to_be_bytes());
        submit[40..48].copy_from_slice(&[
            0xA1,
            HID_REQ_GET_REPORT,
            FEATURE_ID_CALIBRATION,
            0x03,
            2,
            0,
            41,
            0,
        ]);
        sock.write_all(&submit).expect("send get_report");
        let mut ret = [0_u8; 48];
        sock.read_exact(&mut ret).expect("read get_report hdr");
        assert_eq!(i32::from_be_bytes([ret[20], ret[21], ret[22], ret[23]]), 0);
        let actual = u32::from_be_bytes([ret[24], ret[25], ret[26], ret[27]]) as usize;
        assert_eq!(actual, 41);
        let mut cal = vec![0_u8; actual];
        sock.read_exact(&mut cal).expect("read cal");
        assert_eq!(cal[0], FEATURE_ID_CALIBRATION);

        // 4. Send HID Output Report 0x02 on EP 0x03
        let mut out_hdr = [0_u8; 48];
        out_hdr[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        out_hdr[4..8].copy_from_slice(&2_u32.to_be_bytes());
        out_hdr[12..16].copy_from_slice(&USBIP_DIR_OUT.to_be_bytes());
        out_hdr[16..20].copy_from_slice(&EP_HID_OUT.to_be_bytes());
        out_hdr[24..28].copy_from_slice(&48_u32.to_be_bytes());
        out_hdr[32..36].copy_from_slice(&USB_NO_ISO_PACKETS.to_be_bytes());
        let mut out_rep = [0_u8; 48];
        out_rep[0] = 0x02;
        out_rep[3] = 99;
        sock.write_all(&out_hdr).expect("out hdr");
        sock.write_all(&out_rep).expect("out payload");
        sock.read_exact(&mut ret).expect("out ack");
        assert_eq!(i32::from_be_bytes([ret[20], ret[21], ret[22], ret[23]]), 0);

        // 5. Queue one 64B Input report and fetch it on EP 0x84
        let mut input = [0_u8; 64];
        input[0] = 0x01;
        input[1] = 200;
        backend.send_input(&input).expect("queue input");
        let mut in_hdr = [0_u8; 48];
        in_hdr[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        in_hdr[4..8].copy_from_slice(&3_u32.to_be_bytes());
        in_hdr[12..16].copy_from_slice(&USBIP_DIR_IN.to_be_bytes());
        in_hdr[16..20].copy_from_slice(&EP_HID_IN.to_be_bytes());
        in_hdr[24..28].copy_from_slice(&64_u32.to_be_bytes());
        in_hdr[32..36].copy_from_slice(&USB_NO_ISO_PACKETS.to_be_bytes());
        sock.write_all(&in_hdr).expect("in hdr");
        sock.read_exact(&mut ret).expect("in ack");
        let mut got_in = [0_u8; 64];
        sock.read_exact(&mut got_in).expect("in payload");
        assert_eq!(got_in[1], 200);

        // 6. Send 4ch ISO audio frame (384 bytes) on EP 0x01
        let mut iso_hdr = [0_u8; 48];
        iso_hdr[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        iso_hdr[4..8].copy_from_slice(&4_u32.to_be_bytes());
        iso_hdr[12..16].copy_from_slice(&USBIP_DIR_OUT.to_be_bytes());
        iso_hdr[16..20].copy_from_slice(&EP_AUDIO_OUT.to_be_bytes());
        iso_hdr[24..28].copy_from_slice(&384_u32.to_be_bytes());
        iso_hdr[32..36].copy_from_slice(&1_u32.to_be_bytes()); // 1 iso packet
        let mut iso_desc = [0_u8; 16];
        iso_desc[4..8].copy_from_slice(&384_u32.to_be_bytes());
        sock.write_all(&iso_hdr).expect("iso hdr");
        sock.write_all(&vec![0x12_u8; 384]).expect("iso pcm");
        sock.write_all(&iso_desc).expect("iso desc");
        sock.read_exact(&mut ret).expect("iso ack");
        let mut ret_desc = [0_u8; 16];
        sock.read_exact(&mut ret_desc).expect("iso desc ack");
        assert_eq!(
            u32::from_be_bytes([ret_desc[8], ret_desc[9], ret_desc[10], ret_desc[11]]),
            384
        );
        assert_eq!(audio_bytes.load(Ordering::Acquire), 384);

        let ev = backend.poll_event().expect("poll").expect("output event");
        assert!(matches!(ev, UhidEvent::Output(v) if v[3] == 99));
    }
}
