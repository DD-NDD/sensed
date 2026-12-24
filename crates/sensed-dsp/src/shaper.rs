//! Generic dual-harmonic transient shaper with gamma curve, hold window, and attack/release.

use std::f64::consts::PI;

/// Parameters controlling a generic dual-harmonic grip transient shaper.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaperConfig {
    /// Whether dual-harmonic carrier synthesis is enabled for classic rumble.
    pub enabled: bool,
    /// Power-law response curve (`0.5` = square-root boost for crisp low/mid impulses).
    pub gamma: f64,
    /// Hold window in milliseconds preventing short impulses from vanishing.
    pub hold_ms: f64,
}

impl Default for ShaperConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gamma: 0.5,
            hold_ms: 80.0,
        }
    }
}

/// Envelope and dual-harmonic carrier specification for one grip side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaperSide {
    /// Attack time constant in milliseconds.
    pub attack_ms: f64,
    /// Release time constant in milliseconds.
    pub release_ms: f64,
    /// Primary carrier frequency in Hz.
    pub primary_hz: f64,
    /// Primary carrier weight.
    pub primary_weight: f64,
    /// Secondary harmonic carrier frequency in Hz.
    pub harmonic_hz: f64,
    /// Secondary harmonic carrier weight.
    pub harmonic_weight: f64,
}

/// Stateful per-side transient envelope and dual-harmonic phase accumulator.
#[derive(Debug, Clone, Default)]
pub struct TransientShaper {
    env: f64,
    hold_remaining_ms: f64,
    phase_primary: f64,
    phase_harmonic: f64,
}

impl TransientShaper {
    /// Returns `true` while the hold window is sustaining an impulse.
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        self.hold_remaining_ms > 0.0
    }

    /// Synthesizes 16 samples (`8 ms @ 2 kHz`) of grip texture from normalized rumble (`0.0..=1.0`).
    pub fn render_block(
        &mut self,
        input_unit: f64,
        cfg: ShaperConfig,
        side: ShaperSide,
    ) -> [f64; 16] {
        let mut out = [0.0_f64; 16];
        let gamma = if cfg.gamma.is_finite() {
            cfg.gamma.clamp(0.2, 2.0)
        } else {
            0.5
        };
        let mut target = if input_unit.is_finite() && input_unit > 0.0 {
            input_unit.clamp(0.0, 1.0).powf(gamma)
        } else {
            0.0
        };
        if !self.env.is_finite() {
            self.env = 0.0;
        }
        if target > 0.05 {
            self.hold_remaining_ms = if cfg.hold_ms.is_finite() {
                cfg.hold_ms.clamp(0.0, 200.0)
            } else {
                0.0
            };
        } else if self.hold_remaining_ms > 0.0 {
            self.hold_remaining_ms = (self.hold_remaining_ms - 8.0).max(0.0);
            target = target.max(self.env);
        }
        let tau = if target > self.env {
            side.attack_ms
        } else {
            side.release_ms
        };
        let alpha = if tau <= 0.01 {
            1.0
        } else {
            (1.0 - (-8.0 / tau).exp()).clamp(0.0, 1.0)
        };
        self.env += alpha * (target - self.env);
        if self.env < 0.002 && target == 0.0 {
            self.env = 0.0;
        }
        let amp = self.env * 112.0;
        if amp <= 0.5 {
            return out;
        }
        let two_pi = 2.0 * PI;
        let step_p = two_pi * side.primary_hz / 2000.0;
        let step_h = two_pi * side.harmonic_hz / 2000.0;
        for sample in &mut out {
            let carrier = if cfg.enabled {
                self.phase_primary.sin() * side.primary_weight
                    + self.phase_harmonic.sin() * side.harmonic_weight
            } else {
                self.phase_primary.sin()
            };
            *sample = carrier * amp;
            self.phase_primary += step_p;
            while self.phase_primary >= two_pi {
                self.phase_primary -= two_pi;
            }
            self.phase_harmonic += step_h;
            while self.phase_harmonic >= two_pi {
                self.phase_harmonic -= two_pi;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamma_boosts_light_impulse_and_hold_sustains() {
        let mut s = TransientShaper::default();
        let cfg = ShaperConfig::default();
        let side = ShaperSide {
            attack_ms: 3.0,
            release_ms: 10.0,
            primary_hz: 60.0,
            primary_weight: 0.6,
            harmonic_hz: 90.0,
            harmonic_weight: 0.4,
        };
        let b1 = s.render_block(0.16, cfg, side);
        let peak1 = b1.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
        assert!(peak1 > 20.0, "expected sqrt boost on 0.16, got {peak1}");
        assert!(s.is_holding());
        let b2 = s.render_block(0.0, cfg, side);
        let peak2 = b2.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
        assert!(peak2 > 15.0, "expected hold sustain, got {peak2}");
    }
}
