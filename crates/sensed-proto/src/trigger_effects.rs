//! Clean-room `DualSense` adaptive trigger effect decoder and 2 kHz waveform renderer.
//!
//! Supports:
//! - Official production modes: `0x00`/`0x05` (Off/Reset), `0x21` (Feedback),
//!   `0x25` (Weapon), `0x26` (Vibration)
//! - Extended firmware modes: `0x22` (Bow), `0x23` (Galloping), `0x27` (Machine)
//! - Legacy simple fallbacks: `0x01` (Feedback), `0x02` (Weapon), `0x06` (Vibration)
//! - Factory debug/calibration opcodes `0xFC`/`0xFD`/`0xFE` are explicitly mapped to `Off`.

use std::f64::consts::PI;

/// Decoded high-level adaptive trigger effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TriggerEffect {
    /// Disabled / neutral trigger.
    #[default]
    Off,
    /// Continuous resistance starting at `start_zone` (`0..=9`).
    Feedback {
        /// First active zone (`0..=9`).
        start_zone: u8,
        /// Strength level (`1..=8`).
        strength: u8,
    },
    /// Weapon trigger break-point snap.
    Weapon {
        /// Start zone (`2..=7`).
        start_zone: u8,
        /// Release/end zone (`3..=8`).
        end_zone: u8,
        /// Snap force level (`1..=8`).
        strength: u8,
    },
    /// Periodic trigger vibration.
    Vibration {
        /// First active zone (`0..=9`).
        start_zone: u8,
        /// Strength level (`1..=8`).
        strength: u8,
        /// Frequency in Hz.
        frequency_hz: u8,
    },
    /// Bow tension ramp (`0x22`) with snap-back force on release.
    Bow {
        /// First active zone (`0..=8`).
        start_zone: u8,
        /// Full-draw end zone (`1..=9`).
        end_zone: u8,
        /// Draw resistance force (`1..=8`).
        strength: u8,
        /// Release snap-back force (`1..=8`).
        snap_force: u8,
    },
    /// Two-beat rhythmic pulsing pattern (`0x23`).
    Galloping {
        /// First active zone (`0..=8`).
        start_zone: u8,
        /// End zone (`1..=9`).
        end_zone: u8,
        /// First pulse position within cycle (`0..=6`).
        first_foot: u8,
        /// Second pulse position within cycle (`1..=7`).
        second_foot: u8,
        /// Pattern frequency in Hz.
        frequency_hz: u8,
    },
    /// Dual-amplitude cyclic machine-gun vibration (`0x27`).
    Machine {
        /// First active zone (`0..=8`).
        start_zone: u8,
        /// End zone (`1..=9`).
        end_zone: u8,
        /// Primary pulse strength (`1..=8`).
        strength_a: u8,
        /// Secondary pulse strength (`1..=8`).
        strength_b: u8,
        /// Oscillation frequency in Hz.
        frequency_hz: u8,
        /// Envelope period in tenths of a second (`0` = continuous alternation).
        period: u8,
    },
}

/// Per-trigger tuning knobs controlling how decoded effects translate to VCM samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TriggerTuning {
    /// Scale applied to early-zone (`start_zone < 6`) continuous `0x21` Feedback (e.g. L2 aiming).
    pub aim_feedback_scale: f64,
    /// Scale applied to deep-zone (`start_zone >= 6`) continuous `0x21` Feedback (e.g. braking).
    pub deep_feedback_scale: f64,
    /// Scale applied to `0x25` Weapon / `0x22` Bow burst impulse.
    pub weapon_snap_scale: f64,
}

impl Default for TriggerTuning {
    fn default() -> Self {
        Self {
            aim_feedback_scale: 0.0,
            deep_feedback_scale: 1.0,
            weapon_snap_scale: 1.4,
        }
    }
}

/// Stateful renderer turning one [`TriggerEffect`] and physical position (`0..=255`)
/// into 16 signed samples (`-127..=127`) per 8 ms block.
#[derive(Debug, Clone, Default)]
pub struct TriggerRenderer {
    phase: f64,
    phase_click: f64,
    cycle_phase: f64,
    prev_zone: u8,
    prev_kind: u8,
    burst_remaining: u8,
    burst_total: u8,
    burst_amp: f64,
    last_sample: f64,
    was_active: bool,
}

const TWO_PI: f64 = 2.0 * PI;
const DEEP_FB_LUT: [f64; 9] = [0.0, 28.0, 47.09, 63.83, 79.19, 93.62, 96.0, 96.0, 96.0];
/// Number of samples (`2 ms @ 2 kHz`) for smooth release fade-out when exiting a zone.
const RELEASE_FADE_SAMPLES: usize = 4;

fn effect_kind_id(fx: TriggerEffect) -> u8 {
    match fx {
        TriggerEffect::Off => 0,
        TriggerEffect::Feedback { .. } => 1,
        TriggerEffect::Weapon { .. } => 2,
        TriggerEffect::Vibration { .. } => 3,
        TriggerEffect::Bow { .. } => 4,
        TriggerEffect::Galloping { .. } => 5,
        TriggerEffect::Machine { .. } => 6,
    }
}

fn clamp_finite(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

impl TriggerRenderer {
    /// Resets transient burst and cycle state.
    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.phase_click = 0.0;
        self.cycle_phase = 0.0;
        self.prev_zone = 0;
        self.prev_kind = 0;
        self.burst_remaining = 0;
        self.burst_total = 1;
        self.burst_amp = 0.0;
        self.last_sample = 0.0;
        self.was_active = false;
    }

    fn emit_release_fade(&mut self, out: &mut [i8; 16]) {
        if self.last_sample.abs() < 1.0 {
            self.last_sample = 0.0;
            return;
        }
        let start = self.last_sample;
        for (i, sample) in out.iter_mut().take(RELEASE_FADE_SAMPLES).enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let frac = (i as f64 + 1.0) / (RELEASE_FADE_SAMPLES as f64);
            let env = f64::midpoint(1.0, (PI * frac).cos());
            #[allow(clippy::cast_possible_truncation)]
            {
                *sample = (start * env).round().clamp(-127.0, 127.0) as i8;
            }
        }
        self.last_sample = 0.0;
    }

    fn emit_burst(&mut self, out: &mut [i8; 16]) {
        let total = f64::from(self.burst_total.max(1));
        let body_step = TWO_PI * 95.0 / 2000.0;
        let click_step = TWO_PI * 215.0 / 2000.0;
        for sample in out {
            if self.burst_remaining == 0 {
                break;
            }
            let elapsed = total - f64::from(self.burst_remaining);
            // Dual-layer recoil transient: crisp 215 Hz mechanical click + 95 Hz body kick.
            let body_env = (-elapsed / 20.0).exp();
            let click_env = (-elapsed / 4.5).exp();
            let raw =
                self.phase.sin() * 0.90 * body_env + self.phase_click.sin() * 0.62 * click_env;
            let scaled = (raw * self.burst_amp).clamp(-127.0, 127.0);
            #[allow(clippy::cast_possible_truncation)]
            {
                *sample = scaled.round() as i8;
            }
            self.last_sample = scaled;
            self.phase += body_step;
            while self.phase >= TWO_PI {
                self.phase -= TWO_PI;
            }
            self.phase_click += click_step;
            while self.phase_click >= TWO_PI {
                self.phase_click -= TWO_PI;
            }
            self.burst_remaining -= 1;
        }
    }

    fn emit_sine(&mut self, out: &mut [i8; 16], freq_hz: f64, amp: f64) {
        let clamped_amp = clamp_finite(amp, 0.0, 127.0, 0.0);
        let step = TWO_PI * clamp_finite(freq_hz, 10.0, 250.0, 80.0) / 2000.0;
        for sample in out {
            let scaled = (self.phase.sin() * clamped_amp).clamp(-127.0, 127.0);
            #[allow(clippy::cast_possible_truncation)]
            {
                *sample = scaled.round() as i8;
            }
            self.last_sample = scaled;
            self.phase += step;
            while self.phase >= TWO_PI {
                self.phase -= TWO_PI;
            }
        }
    }

    /// Renders one 8 ms block (`16` samples at 2 kHz), returning `(samples, is_burst)`.
    #[allow(clippy::too_many_lines)]
    pub fn render(
        &mut self,
        effect: TriggerEffect,
        position: u8,
        tuning: TriggerTuning,
    ) -> ([i8; 16], bool) {
        let mut out = [0_i8; 16];
        let zone = ((u16::from(position) * 10) / 256).min(9) as u8;
        let kind = effect_kind_id(effect);
        let kind_changed = kind != self.prev_kind;
        if kind_changed {
            self.burst_remaining = 0;
            self.phase = 0.0;
            self.cycle_phase = 0.0;
            self.prev_kind = kind;
        }
        let mut is_burst = false;
        let mut produced_active = false;
        let aim_scale = clamp_finite(tuning.aim_feedback_scale, 0.0, 3.5, 0.0);
        let deep_scale = clamp_finite(tuning.deep_feedback_scale, 0.0, 3.0, 1.0);
        let snap_scale = clamp_finite(tuning.weapon_snap_scale, 0.0, 2.5, 1.4);

        match effect {
            TriggerEffect::Off => {
                self.burst_remaining = 0;
                self.phase = 0.0;
                self.phase_click = 0.0;
                self.cycle_phase = 0.0;
            }
            TriggerEffect::Feedback {
                start_zone,
                strength,
            } => {
                if zone >= start_zone && strength > 0 {
                    let idx = usize::from(strength.min(8));
                    let amp = if start_zone < 6 {
                        (8.0 * f64::from(strength.min(8))) * aim_scale
                    } else {
                        DEEP_FB_LUT[idx] * deep_scale
                    };
                    self.emit_sine(&mut out, 85.0, amp);
                    produced_active = amp > 0.0;
                } else {
                    self.phase = 0.0;
                }
            }
            TriggerEffect::Weapon {
                start_zone,
                end_zone: _,
                strength,
            } => {
                if !kind_changed && self.prev_zone < start_zone && zone >= start_zone {
                    let delta = zone.abs_diff(self.prev_zone).clamp(1, 5);
                    let vel_scale = 0.84 + 0.08 * f64::from(delta - 1);
                    let base = (45.0 + 18.0 * f64::from(strength.min(8))).min(127.0);
                    let scaled = (base * snap_scale).min(127.0);
                    self.burst_amp = (scaled * vel_scale).min(127.0);
                    self.burst_remaining = 44;
                    self.burst_total = 44;
                    self.phase = 0.0;
                    self.phase_click = 0.0;
                }
                if self.burst_remaining > 0 {
                    is_burst = true;
                    produced_active = true;
                    self.emit_burst(&mut out);
                }
            }
            TriggerEffect::Vibration {
                start_zone,
                strength,
                frequency_hz,
            } => {
                if zone >= start_zone && strength > 0 && frequency_hz > 0 {
                    let s = f64::from(strength.min(8));
                    let f = f64::from(frequency_hz);
                    if frequency_hz < 55 {
                        is_burst = true;
                        // Sub-55 Hz (e.g. 18 Hz machine-gun fire) is below a VCM trigger's
                        // resonant floor; modulate a crisp 95/215 Hz recoil kick at the fire rate.
                        let amp = ((52.0 + 10.0 * s) * deep_scale).min(120.0);
                        let rate_step = f.max(1.0) / 2000.0;
                        let body_step = TWO_PI * 95.0 / 2000.0;
                        let click_step = TWO_PI * 215.0 / 2000.0;
                        for sample in &mut out {
                            let body_env = (-self.cycle_phase * 7.5).exp();
                            let click_env = (-self.cycle_phase * 22.0).exp();
                            let raw = self.phase.sin() * 0.85 * body_env
                                + self.phase_click.sin() * 0.55 * click_env;
                            let scaled = (raw * amp).clamp(-127.0, 127.0);
                            #[allow(clippy::cast_possible_truncation)]
                            {
                                *sample = scaled.round() as i8;
                            }
                            self.last_sample = scaled;
                            self.phase += body_step;
                            while self.phase >= TWO_PI {
                                self.phase -= TWO_PI;
                            }
                            self.phase_click += click_step;
                            while self.phase_click >= TWO_PI {
                                self.phase_click -= TWO_PI;
                            }
                            self.cycle_phase += rate_step;
                            while self.cycle_phase >= 1.0 {
                                self.cycle_phase -= 1.0;
                                // Re-align carrier phase on each shot pulse for identical crispness.
                                self.phase = 0.0;
                                self.phase_click = 0.0;
                            }
                        }
                    } else {
                        let amp = (14.0 * s).min(112.0);
                        self.emit_sine(&mut out, f, amp);
                    }
                    produced_active = true;
                } else {
                    self.phase = 0.0;
                    self.phase_click = 0.0;
                    self.cycle_phase = 0.0;
                }
            }
            TriggerEffect::Bow {
                start_zone,
                end_zone,
                strength,
                snap_force,
            } => {
                // Snap-back impulse when releasing across the bow draw zone (skip first tick after mode switch).
                if !kind_changed && self.prev_zone >= end_zone && zone < end_zone {
                    let delta = zone.abs_diff(self.prev_zone).clamp(1, 5);
                    let vel_scale = 0.84 + 0.08 * f64::from(delta - 1);
                    let base = (40.0 + 14.0 * f64::from(snap_force.min(8))).min(127.0);
                    let scaled = (base * snap_scale).min(127.0);
                    self.burst_amp = (scaled * vel_scale).min(127.0);
                    self.burst_remaining = 32;
                    self.burst_total = 32;
                    self.phase = 0.0;
                    self.phase_click = 0.0;
                }
                if self.burst_remaining > 0 {
                    is_burst = true;
                    produced_active = true;
                    self.emit_burst(&mut out);
                } else if zone >= start_zone && strength > 0 {
                    let span = f64::from(end_zone.saturating_sub(start_zone).max(1));
                    let progress = (f64::from(zone.saturating_sub(start_zone)) / span).min(1.0);
                    let amp = (20.0 + 11.0 * f64::from(strength.min(8)))
                        * (0.45 + 0.55 * progress)
                        * deep_scale;
                    self.emit_sine(&mut out, 75.0, amp);
                    produced_active = amp > 0.0;
                }
            }
            TriggerEffect::Galloping {
                start_zone,
                end_zone,
                first_foot,
                second_foot,
                frequency_hz,
            } => {
                if zone >= start_zone && zone <= end_zone && frequency_hz > 0 {
                    produced_active = true;
                    let step = f64::from(frequency_hz.clamp(1, 100)) / 2000.0;
                    let carrier_step = TWO_PI * 95.0 / 2000.0;
                    let f1 = f64::from(first_foot.min(6)) / 8.0;
                    let f2 = f64::from(second_foot.clamp(first_foot.saturating_add(1), 7)) / 8.0;
                    for sample in &mut out {
                        let raw_d1 = (self.cycle_phase - f1).abs();
                        let d1 = raw_d1.min(1.0 - raw_d1);
                        let raw_d2 = (self.cycle_phase - f2).abs();
                        let d2 = raw_d2.min(1.0 - raw_d2);
                        let d = d1.min(d2);
                        let env = if d < 0.08 {
                            1.0 - 0.85 * (d / 0.08)
                        } else {
                            0.15
                        };
                        let scaled = (self.phase.sin() * 88.0 * env).clamp(-127.0, 127.0);
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *sample = scaled.round() as i8;
                        }
                        self.last_sample = scaled;
                        self.phase += carrier_step;
                        while self.phase >= TWO_PI {
                            self.phase -= TWO_PI;
                        }
                        self.cycle_phase += step;
                        while self.cycle_phase >= 1.0 {
                            self.cycle_phase -= 1.0;
                        }
                    }
                }
            }
            TriggerEffect::Machine {
                start_zone,
                end_zone,
                strength_a,
                strength_b,
                frequency_hz,
                period,
            } => {
                if zone >= start_zone && zone <= end_zone && frequency_hz > 0 {
                    produced_active = true;
                    let amp_a = (14.0 * f64::from(strength_a.min(8))).min(112.0);
                    let amp_b = (14.0 * f64::from(strength_b.min(8))).min(112.0);
                    let mod_hz = if period == 0 {
                        f64::from(frequency_hz.max(1)) * 0.5
                    } else {
                        10.0 / f64::from(period)
                    };
                    let step = mod_hz.clamp(0.5, 50.0) / 2000.0;
                    let carrier_step = TWO_PI * f64::from(frequency_hz.clamp(10, 250)) / 2000.0;
                    for sample in &mut out {
                        let blend = 0.5 - 0.5 * (self.cycle_phase * TWO_PI).cos();
                        let amp = amp_a + (amp_b - amp_a) * blend;
                        let scaled = (self.phase.sin() * amp).clamp(-127.0, 127.0);
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *sample = scaled.round() as i8;
                        }
                        self.last_sample = scaled;
                        self.phase += carrier_step;
                        while self.phase >= TWO_PI {
                            self.phase -= TWO_PI;
                        }
                        self.cycle_phase += step;
                        while self.cycle_phase >= 1.0 {
                            self.cycle_phase -= 1.0;
                        }
                    }
                }
            }
        }
        if !produced_active && self.was_active {
            self.emit_release_fade(&mut out);
        } else if !produced_active {
            self.last_sample = 0.0;
        }
        self.was_active = produced_active;
        self.prev_zone = zone;
        (out, is_burst)
    }
}

/// Decodes the 3-bit per-zone force packed across `fx[3..=6]` at `start_zone * 3`,
/// falling back to the maximum across active zones in `mask` when that zone's nibble is 0.
fn decode_packed_zone_strength(fx: &[u8; 11], mask: u16, start_zone: u8) -> u8 {
    let packed = u64::from_le_bytes([fx[3], fx[4], fx[5], fx[6], fx[7], 0, 0, 0]);
    let nibble_at = |zone: u8| -> u8 {
        let shift = u32::from(zone) * 3;
        ((packed >> shift) & 0x07) as u8
    };
    let raw = match nibble_at(start_zone) {
        0 => (0_u8..10)
            .filter(|&z| (mask & (1 << z)) != 0)
            .map(nibble_at)
            .max()
            .unwrap_or(0),
        v => v,
    };
    raw.saturating_add(1).min(8)
}

fn zone_from_pos(pos: u8) -> u8 {
    ((u16::from(pos) * 10) / 256).min(9) as u8
}

fn strength_from_byte(val: u8) -> u8 {
    ((u16::from(val) * 8) / 256).clamp(1, 8) as u8
}

/// Decodes a raw 11-byte `DualSense` adaptive trigger block into [`TriggerEffect`].
#[must_use]
#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub fn decode_trigger_block(fx: &[u8; 11]) -> TriggerEffect {
    match fx[0] {
        // Explicit Off / Reset / factory debug & calibration opcodes (never activate).
        0x00 | 0x05 | 0xFC..=0xFE => TriggerEffect::Off,
        // Legacy simple Feedback (0x01)
        0x01 => {
            if fx[2] == 0 {
                return TriggerEffect::Off;
            }
            TriggerEffect::Feedback {
                start_zone: zone_from_pos(fx[1]),
                strength: strength_from_byte(fx[2]),
            }
        }
        // Legacy simple Weapon (0x02)
        0x02 => {
            if fx[3] == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = zone_from_pos(fx[1]).clamp(2, 7);
            let end_zone = zone_from_pos(fx[2]).clamp(start_zone.saturating_add(1), 8);
            TriggerEffect::Weapon {
                start_zone,
                end_zone,
                strength: strength_from_byte(fx[3]),
            }
        }
        // Legacy simple Vibration (0x06): fx[2] is 0..=63 amplitude.
        0x06 => {
            if fx[1] == 0 || fx[2] == 0 {
                return TriggerEffect::Off;
            }
            let strength = ((u16::from(fx[2].min(63)) * 8) / 64).clamp(1, 8) as u8;
            TriggerEffect::Vibration {
                start_zone: zone_from_pos(fx[3]),
                strength,
                frequency_hz: fx[1].max(10),
            }
        }
        0x21 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(9);
            let strength = decode_packed_zone_strength(fx, mask, start_zone);
            TriggerEffect::Feedback {
                start_zone,
                strength,
            }
        }
        // Extended Bow (0x22)
        0x22 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(8);
            let highest_bit = 15_u32.saturating_sub(mask.leading_zeros());
            let end_zone = u8::try_from(highest_bit)
                .unwrap_or(9)
                .clamp(start_zone.saturating_add(1), 9);
            let strength = (fx[3] & 0x07).saturating_add(1).min(8);
            let snap_force = ((fx[3] >> 3) & 0x07).saturating_add(1).min(8);
            TriggerEffect::Bow {
                start_zone,
                end_zone,
                strength,
                snap_force,
            }
        }
        // Extended Galloping (0x23)
        0x23 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 || fx[4] == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(8);
            let highest_bit = 15_u32.saturating_sub(mask.leading_zeros());
            let end_zone = u8::try_from(highest_bit)
                .unwrap_or(9)
                .clamp(start_zone.saturating_add(1), 9);
            let first_foot = (fx[3] & 0x07).min(6);
            let second_foot = ((fx[3] >> 3) & 0x07).clamp(first_foot.saturating_add(1), 7);
            TriggerEffect::Galloping {
                start_zone,
                end_zone,
                first_foot,
                second_foot,
                frequency_hz: fx[4],
            }
        }
        0x25 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(2).clamp(2, 7);
            let highest_bit = 15_u32.saturating_sub(mask.leading_zeros());
            let end_zone = u8::try_from(highest_bit)
                .unwrap_or(8)
                .clamp(start_zone.saturating_add(1), 8);
            let strength = (fx[3] & 0x07).saturating_add(1).min(8);
            TriggerEffect::Weapon {
                start_zone,
                end_zone,
                strength,
            }
        }
        0x26 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 || fx[9] == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(9);
            let strength = decode_packed_zone_strength(fx, mask, start_zone);
            let frequency_hz = fx[9].max(10);
            TriggerEffect::Vibration {
                start_zone,
                strength,
                frequency_hz,
            }
        }
        // Extended Machine (0x27)
        0x27 => {
            let mask = u16::from_le_bytes([fx[1], fx[2]]) & 0x03FF;
            if mask == 0 || fx[4] == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(8);
            let highest_bit = 15_u32.saturating_sub(mask.leading_zeros());
            let end_zone = u8::try_from(highest_bit)
                .unwrap_or(9)
                .clamp(start_zone.saturating_add(1), 9);
            let strength_a = (fx[3] & 0x07).saturating_add(1).min(8);
            let strength_b = ((fx[3] >> 3) & 0x07).saturating_add(1).min(8);
            TriggerEffect::Machine {
                start_zone,
                end_zone,
                strength_a,
                strength_b,
                frequency_hz: fx[4],
                period: fx[5],
            }
        }
        _ => TriggerEffect::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aim_feedback_silenced_deep_feedback_and_weapon_snap_render() {
        let mut r = TriggerRenderer::default();
        let tuning = TriggerTuning::default();

        let aim = TriggerEffect::Feedback {
            start_zone: 0,
            strength: 2,
        };
        let (aim_out, _) = r.render(aim, 200, tuning);
        assert!(aim_out.iter().all(|&s| s == 0));

        let brake = TriggerEffect::Feedback {
            start_zone: 7,
            strength: 2,
        };
        let (brake_out, _) = r.render(brake, 210, tuning);
        assert!(brake_out.iter().any(|&s| s != 0));

        let mut wr = TriggerRenderer::default();
        let weapon = TriggerEffect::Weapon {
            start_zone: 4,
            end_zone: 6,
            strength: 2,
        };
        let _ = wr.render(weapon, 0, tuning);
        let (snap, burst) = wr.render(weapon, 130, tuning);
        assert!(burst);
        assert!(snap.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) >= 60);
    }

    #[test]
    fn decode_handles_zero_mask_packed_zone7_and_weapon_bitmask() {
        let mut fb_zero = [0_u8; 11];
        fb_zero[0] = 0x21;
        assert_eq!(decode_trigger_block(&fb_zero), TriggerEffect::Off);

        let mut vib_zero = [0_u8; 11];
        vib_zero[0] = 0x26;
        vib_zero[9] = 60;
        assert_eq!(decode_trigger_block(&vib_zero), TriggerEffect::Off);

        let mut fb_zone7 = [0_u8; 11];
        fb_zone7[0] = 0x21;
        fb_zone7[1] = 0x80;
        fb_zone7[2] = 0x00;
        fb_zone7[5] = 5 << 5;
        assert_eq!(
            decode_trigger_block(&fb_zone7),
            TriggerEffect::Feedback {
                start_zone: 7,
                strength: 6,
            }
        );

        let mut fb_fallback = [0_u8; 11];
        fb_fallback[0] = 0x21;
        fb_fallback[1] = 0x80;
        fb_fallback[2] = 0x01;
        fb_fallback[6] = 4;
        assert_eq!(
            decode_trigger_block(&fb_fallback),
            TriggerEffect::Feedback {
                start_zone: 7,
                strength: 5,
            }
        );

        let mut vib_zone7 = [0_u8; 11];
        vib_zone7[0] = 0x26;
        vib_zone7[1] = 0x80;
        vib_zone7[5] = 3 << 5;
        vib_zone7[9] = 90;
        assert_eq!(
            decode_trigger_block(&vib_zone7),
            TriggerEffect::Vibration {
                start_zone: 7,
                strength: 4,
                frequency_hz: 90,
            }
        );

        let mut w_zero = [0_u8; 11];
        w_zero[0] = 0x25;
        assert_eq!(decode_trigger_block(&w_zero), TriggerEffect::Off);

        let mut w_3_6 = [0_u8; 11];
        w_3_6[0] = 0x25;
        w_3_6[1..3].copy_from_slice(&0x0048_u16.to_le_bytes());
        w_3_6[3] = 4;
        assert_eq!(
            decode_trigger_block(&w_3_6),
            TriggerEffect::Weapon {
                start_zone: 3,
                end_zone: 6,
                strength: 5,
            }
        );

        let mut w_4_8 = [0_u8; 11];
        w_4_8[0] = 0x25;
        w_4_8[1..3].copy_from_slice(&0x0110_u16.to_le_bytes());
        w_4_8[3] = 7;
        assert_eq!(
            decode_trigger_block(&w_4_8),
            TriggerEffect::Weapon {
                start_zone: 4,
                end_zone: 8,
                strength: 8,
            }
        );
    }

    #[test]
    fn decode_and_render_extended_and_legacy_modes_and_block_debug_opcodes() {
        // Factory debug/calibration bytes MUST stay Off.
        for op in [0x00_u8, 0x05, 0xFC, 0xFD, 0xFE] {
            let mut raw = [0xFF_u8; 11];
            raw[0] = op;
            assert_eq!(decode_trigger_block(&raw), TriggerEffect::Off);
        }

        // Bow (0x22)
        let mut bow = [0_u8; 11];
        bow[0] = 0x22;
        bow[1..3].copy_from_slice(&0x0084_u16.to_le_bytes()); // zones 2..=7
        bow[3] = 3 | (5 << 3); // strength=4, snap=6
        let fx_bow = decode_trigger_block(&bow);
        assert_eq!(
            fx_bow,
            TriggerEffect::Bow {
                start_zone: 2,
                end_zone: 7,
                strength: 4,
                snap_force: 6,
            }
        );
        let mut r = TriggerRenderer::default();
        let (draw_out, draw_burst) = r.render(fx_bow, 200, TriggerTuning::default());
        assert!(!draw_burst && draw_out.iter().any(|&s| s != 0));
        let (release_out, release_burst) = r.render(fx_bow, 100, TriggerTuning::default());
        assert!(release_burst && release_out.iter().any(|&s| s != 0));

        // Galloping (0x23)
        let mut gal = [0_u8; 11];
        gal[0] = 0x23;
        gal[1..3].copy_from_slice(&0x0102_u16.to_le_bytes()); // zones 1..=8
        gal[3] = 1 | (4 << 3);
        gal[4] = 20;
        let fx_gal = decode_trigger_block(&gal);
        assert_eq!(
            fx_gal,
            TriggerEffect::Galloping {
                start_zone: 1,
                end_zone: 8,
                first_foot: 1,
                second_foot: 4,
                frequency_hz: 20,
            }
        );
        let (gal_out, _) = r.render(fx_gal, 128, TriggerTuning::default());
        assert!(gal_out.iter().any(|&s| s != 0));

        // Machine (0x27)
        let mut mac = [0_u8; 11];
        mac[0] = 0x27;
        mac[1..3].copy_from_slice(&0x0204_u16.to_le_bytes()); // zones 2..=9
        mac[3] = 2 | (6 << 3); // strength_a=3, strength_b=7
        mac[4] = 60;
        mac[5] = 2;
        let fx_mac = decode_trigger_block(&mac);
        assert_eq!(
            fx_mac,
            TriggerEffect::Machine {
                start_zone: 2,
                end_zone: 9,
                strength_a: 3,
                strength_b: 7,
                frequency_hz: 60,
                period: 2,
            }
        );
        let (mac_out, _) = r.render(fx_mac, 150, TriggerTuning::default());
        assert!(mac_out.iter().any(|&s| s != 0));

        // Legacy simple modes: 0x01, 0x02, 0x06
        let mut l_fb = [0_u8; 11];
        l_fb[0] = 0x01;
        l_fb[1] = 180;
        l_fb[2] = 200;
        assert!(matches!(
            decode_trigger_block(&l_fb),
            TriggerEffect::Feedback { .. }
        ));

        let mut l_wp = [0_u8; 11];
        l_wp[0] = 0x02;
        l_wp[1] = 80;
        l_wp[2] = 180;
        l_wp[3] = 220;
        assert!(matches!(
            decode_trigger_block(&l_wp),
            TriggerEffect::Weapon { .. }
        ));

        let mut legacy_vib = [0_u8; 11];
        legacy_vib[0] = 0x06;
        legacy_vib[1] = 75;
        legacy_vib[2] = 190;
        legacy_vib[3] = 100;
        assert!(matches!(
            decode_trigger_block(&legacy_vib),
            TriggerEffect::Vibration {
                frequency_hz: 75,
                ..
            }
        ));
    }

    #[test]
    fn weapon_fast_pull_jumping_past_end_zone_still_fires_snap() {
        let mut wr = TriggerRenderer::default();
        let tuning = TriggerTuning::default();
        let weapon = TriggerEffect::Weapon {
            start_zone: 3,
            end_zone: 5,
            strength: 4,
        };
        let _ = wr.render(weapon, 0, tuning);
        let (snap, burst) = wr.render(weapon, 255, tuning);
        assert!(burst);
        assert!(snap.iter().any(|&s| s != 0));
    }

    #[test]
    fn weapon_fast_pull_hits_harder_and_zone_exit_fades_smoothly() {
        let tuning = TriggerTuning::default();
        let fx = TriggerEffect::Weapon {
            start_zone: 3,
            end_zone: 6,
            strength: 5,
        };
        let mut slow_r = TriggerRenderer::default();
        let _ = slow_r.render(fx, 60, tuning);
        let (slow, _) = slow_r.render(fx, 85, tuning);
        let slow_peak = slow.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);

        let mut fast_r = TriggerRenderer::default();
        let _ = fast_r.render(fx, 30, tuning);
        let (fast, _) = fast_r.render(fx, 180, tuning);
        let fast_peak = fast.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(
            fast_peak > slow_peak,
            "expected velocity-sensitive snap: slow={slow_peak}, fast={fast_peak}"
        );

        let mut fb_r = TriggerRenderer::default();
        let fb = TriggerEffect::Feedback {
            start_zone: 7,
            strength: 6,
        };
        let mut last = 0_i8;
        for _ in 0..5 {
            let (b, _) = fb_r.render(fb, 210, tuning);
            last = b[15];
        }
        let (exit_b, _) = fb_r.render(fb, 10, tuning);
        assert!(
            (i32::from(exit_b[0]) - i32::from(last)).abs() < 20,
            "expected smooth exit fade: last={last}, next={}",
            exit_b[0]
        );
        assert_eq!(exit_b[4], 0);
    }

    #[test]
    fn low_freq_vibration_synthesizes_pulsed_vcm_kicks() {
        let mut r = TriggerRenderer::default();
        let fx = TriggerEffect::Vibration {
            start_zone: 0,
            strength: 4,
            frequency_hz: 18,
        };
        let (first, burst) = r.render(fx, 180, TriggerTuning::default());
        assert!(burst);
        let peak = first.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(
            peak >= 70,
            "expected strong pulsed VCM kick for 18 Hz MG trigger, got {peak}"
        );
        // After ~45 ms (block 6), decay drops well below initial peak before the next 18 Hz pulse.
        let mut quietest = peak;
        for _ in 0..6 {
            let (blk, _) = r.render(fx, 180, TriggerTuning::default());
            let p = blk.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            quietest = quietest.min(p);
        }
        assert!(
            quietest < peak / 2,
            "expected clear pulsing modulation at 18 Hz: peak={peak}, trough={quietest}"
        );
    }
}
