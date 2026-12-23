//! Cross-platform 4-channel `DualSense` audio haptics capture & feeder.
//!
//! - On Unix, manages the `PipeWire`/`PulseAudio` 4ch null sink and captures
//!   via dynamically loaded `libpulse-simple.so.0` (zero C headers required).
//! - On all platforms (including Windows USB/IP composite audio), provides
//!   [`PcmHapticsFeeder`] to decimate raw 4ch 48 kHz `s16le` PCM into 2 kHz
//!   [`sensed_core::HapticBlock2k`] blocks.

pub mod feeder;
#[cfg(unix)]
mod unix;

pub use feeder::{
    AudioHealth, BYTES_PER_FRAME, CAPTURE_CHUNK_BYTES, CAPTURE_FRAMES, PcmHapticsFeeder,
};
#[cfg(unix)]
pub use unix::{
    AudioEndpoint, CommandOutput, PactlRunner, SystemPactlRunner, build_null_sink_args,
    ensure_virtual_sink, init_pulse_env, probe_pulse_library,
};
