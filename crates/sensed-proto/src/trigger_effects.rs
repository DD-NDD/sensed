//! Clean-room `DualSense` adaptive trigger effect decoder and 2 kHz waveform renderer.
//!
//! Renders discrete physical sensations (resistance feedback, weapon break-point
//! snap, and trigger vibration) into signed 16-sample (`8 ms @ 2 kHz`) blocks.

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
}

/// Per-trigger tuning knobs controlling how decoded effects translate to VCM samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TriggerTuning {
    /// Scale applied to early-zone (`start_zone < 6`) continuous `0x21` Feedback (e.g. L2 aiming).
    pub aim_feedback_scale: f64,
    /// Scale applied to deep-zone (`start_zone >= 6`) continuous `0x21` Feedback (e.g. braking).
    pub deep_feedback_scale: f64,
    /// Scale applied to `0x25` Weapon break-point burst impulse.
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
    prev_zone: u8,
    burst_remaining: u8,
    burst_amp: f64,
}

impl TriggerRenderer {
    /// Resets transient burst state.
    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_zone = 0;
        self.burst_remaining = 0;
        self.burst_amp = 0.0;
    }

    /// Renders one 8 ms block (`16` samples at 2 kHz), returning `(samples, is_burst)`.
    pub fn render(
        &mut self,
        effect: TriggerEffect,
        position: u8,
        tuning: TriggerTuning,
    ) -> ([i8; 16], bool) {
        let mut out = [0_i8; 16];
        let zone = ((u16::from(position) * 10) / 256).min(9) as u8;
        let mut is_burst = false;

        match effect {
            TriggerEffect::Off => {
                self.burst_remaining = 0;
            }
            TriggerEffect::Feedback {
                start_zone,
                strength,
            } => {
                if zone >= start_zone && strength > 0 {
                    let level = f64::from(strength.min(8));
                    let amp = if start_zone < 6 {
                        (8.0 * level) * tuning.aim_feedback_scale.clamp(0.0, 3.5)
                    } else {
                        (28.0 * level.powf(0.75)).min(96.0)
                            * tuning.deep_feedback_scale.clamp(0.0, 3.0)
                    };
                    for sample in &mut out {
                        let v = (self.phase.sin() * amp).round().clamp(-127.0, 127.0);
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *sample = v as i8;
                        }
                        self.phase = (self.phase + 2.0 * PI * 85.0 / 2000.0) % (2.0 * PI);
                    }
                }
            }
            TriggerEffect::Weapon {
                start_zone,
                end_zone: _,
                strength,
            } => {
                if self.prev_zone < start_zone && zone >= start_zone {
                    let base = (45.0 + 18.0 * f64::from(strength.min(8))).min(127.0);
                    self.burst_amp = (base * tuning.weapon_snap_scale.clamp(0.0, 2.5)).min(127.0);
                    self.burst_remaining = 24; // 12 ms crisp snap at 2 kHz
                }
                if self.burst_remaining > 0 {
                    is_burst = true;
                    for sample in &mut out {
                        if self.burst_remaining == 0 {
                            break;
                        }
                        let env = f64::from(self.burst_remaining) / 24.0;
                        let v = (self.phase.sin() * self.burst_amp * env)
                            .round()
                            .clamp(-127.0, 127.0);
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *sample = v as i8;
                        }
                        self.phase = (self.phase + 2.0 * PI * 140.0 / 2000.0) % (2.0 * PI);
                        self.burst_remaining -= 1;
                    }
                }
            }
            TriggerEffect::Vibration {
                start_zone,
                strength,
                frequency_hz,
            } => {
                if zone >= start_zone && strength > 0 && frequency_hz > 0 {
                    let amp = (14.0 * f64::from(strength.min(8))).min(112.0);
                    let freq = f64::from(frequency_hz.clamp(10, 250));
                    for sample in &mut out {
                        let v = (self.phase.sin() * amp).round().clamp(-127.0, 127.0);
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *sample = v as i8;
                        }
                        self.phase = (self.phase + 2.0 * PI * freq / 2000.0) % (2.0 * PI);
                    }
                }
            }
        }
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

/// Decodes a raw 11-byte `DualSense` adaptive trigger block into [`TriggerEffect`].
#[must_use]
pub fn decode_trigger_block(fx: &[u8; 11]) -> TriggerEffect {
    match fx[0] {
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
            if mask == 0 {
                return TriggerEffect::Off;
            }
            let start_zone = u8::try_from(mask.trailing_zeros()).unwrap_or(0).min(9);
            let strength = decode_packed_zone_strength(fx, mask, start_zone);
            let frequency_hz = fx[9].max(20);
            TriggerEffect::Vibration {
                start_zone,
                strength,
                frequency_hz,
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
        // 0x21 and 0x26 with mask == 0 -> Off.
        let mut fb_zero = [0_u8; 11];
        fb_zero[0] = 0x21;
        assert_eq!(decode_trigger_block(&fb_zero), TriggerEffect::Off);

        let mut vib_zero = [0_u8; 11];
        vib_zero[0] = 0x26;
        vib_zero[9] = 60;
        assert_eq!(decode_trigger_block(&vib_zero), TriggerEffect::Off);

        // 0x21 Feedback with zone 7 set (mask = 1 << 7 = 0x0080) and force 5 at bits 21..23 (fx[5] >> 5).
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

        // 0x21 fallback: start_zone nibble is 0, another active zone (zone 8 at bits 24..26) has force 4.
        let mut fb_fallback = [0_u8; 11];
        fb_fallback[0] = 0x21;
        fb_fallback[1] = 0x80;
        fb_fallback[2] = 0x01; // zones 7 and 8
        fb_fallback[6] = 4; // bits 24..26 -> zone 8
        assert_eq!(
            decode_trigger_block(&fb_fallback),
            TriggerEffect::Feedback {
                start_zone: 7,
                strength: 5,
            }
        );

        // 0x26 Vibration with zone 7 force at bits 21..23.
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

        // 0x25 Weapon bitmask cases.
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
    fn weapon_fast_pull_jumping_past_end_zone_still_fires_snap() {
        let mut wr = TriggerRenderer::default();
        let tuning = TriggerTuning::default();
        let weapon = TriggerEffect::Weapon {
            start_zone: 3,
            end_zone: 5,
            strength: 4,
        };
        let _ = wr.render(weapon, 0, tuning); // prev_zone = 0 (< start_zone 3)
        let (snap, burst) = wr.render(weapon, 255, tuning); // jumps straight to zone 9 (> end_zone 5)
        assert!(burst);
        assert!(snap.iter().any(|&s| s != 0));
    }
}
