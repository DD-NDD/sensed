//! Pure textbook DSP pipeline for `sensed`.
//!
//! Includes:
//! - [`decimator`]: 2-stage 48 kHz -> 8 kHz -> 2 kHz anti-aliasing Blackman-sinc FIR decimator.
//! - [`eq`]: Optional 2 kHz `f64` peaking Biquad EQ and sweep resonance analyzer.
//! - [`shaper`]: Generic dual-harmonic transient shaper (`gamma`, `hold_ms`, attack/release).
//! - [`limiter`]: Floating-point Slow Makeup AGC, C1 `tanh` soft-knee limiter, and RMS thermal limiter.
//! - [`arbiter`]: Multi-policy single-channel trigger arbiter (`Mix`, `WeightedMix`, `Priority`, `Firmware`).
//! - [`pipeline`]: Unified `HapticsPipeline` producing 8 ms (16-subframe) stereo grip + trigger frames.

#![forbid(unsafe_code)]

pub mod arbiter;
pub mod decimator;
pub mod eq;
pub mod limiter;
pub mod pipeline;
pub mod shaper;
