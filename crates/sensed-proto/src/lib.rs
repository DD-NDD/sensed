//! Clean-room wire protocol codecs for `sensed`.
//!
//! Includes:
//! - [`flydigi_v3`]: Flydigi APEX 6 Pro (`k6`, `DeviceType 0x96`) framed packets.
//! - [`lighting`]: Flydigi V3 RAM-4 (`0xA3`/`0xA4`) lighting envelope encoder/decoder.
//! - [`trigger_effects`]: `DualSense` adaptive trigger decoder and 2 kHz waveform renderer.
//! - [`dualsense`]: Sony `DualSense` USB Output Report `0x02` parser (interoperability layout).
//! - [`hid_descriptor`]: Original USB HID Report Descriptor authored from public HID specs.
//! - [`checksum`]: Standard CRC-16-CCITT and IEEE CRC-32 helpers.
//!
//! No copyleft third-party code, copied HID report descriptors, or vendor firmware blobs are included.

#![forbid(unsafe_code)]

pub mod checksum;
pub mod dualsense;
pub mod flydigi_v3;
pub mod hid_descriptor;
pub mod lighting;
pub mod trigger_effects;
