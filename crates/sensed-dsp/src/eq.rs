//! Optional 2 kHz `f64` peaking Biquad EQ for compensating VCM actuator resonance,
//! plus pure-math sweep resonance analysis for `sensed calibrate`.

use std::f64::consts::TAU;

const SAMPLE_RATE_HZ: f64 = 2000.0;

/// Configuration for the optional single-band peaking EQ applied to grip actuators.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqConfig {
    /// Enable the peaking EQ filter (defaults to `false` for backward compatibility).
    pub enabled: bool,
    /// Center frequency in Hz (`30.0..=400.0`).
    pub freq_hz: f64,
    /// Gain in dB (`-12.0..=6.0`; negative tames a booming chassis resonance).
    pub gain_db: f64,
    /// Quality factor `Q` (`0.5..=8.0`).
    pub q: f64,
}

impl Default for EqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            freq_hz: 65.0,
            gain_db: -4.0,
            q: 2.0,
        }
    }
}

/// Recommended peaking-EQ notch derived from a hardware IMU acceleration sweep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepRecommendation {
    /// Detected primary resonance frequency `f0` in Hz.
    pub peak_hz: f64,
    /// Peak SNR above idle noise floor in dB.
    pub peak_snr_db: f64,
    /// Excess peak over the broadband median in dB.
    pub excess_db: f64,
    /// Suggested gentle peaking EQ gain in dB (`-6.0..=-1.5`).
    pub recommended_gain_db: f64,
    /// Suggested peaking EQ `Q`.
    pub recommended_q: f64,
}

/// Analyzes `(freq_hz, accel_rms)` sweep measurements against `idle_rms` and returns a
/// conservative notch recommendation when a clear mechanical resonance (`>= 4 dB` excess) exists.
#[must_use]
pub fn analyze_resonance_sweep(idle_rms: f64, bands: &[(f64, f64)]) -> Option<SweepRecommendation> {
    if bands.len() < 3 || !idle_rms.is_finite() || idle_rms <= 0.0 {
        return None;
    }
    let mut snrs: Vec<(f64, f64)> = bands
        .iter()
        .filter(|&&(f, rms)| f.is_finite() && rms.is_finite() && f >= 25.0 && rms > 0.0)
        .map(|&(f, rms)| (f, 20.0 * (rms / idle_rms).log10()))
        .collect();
    if snrs.len() < 3 {
        return None;
    }
    let (peak_hz, peak_snr_db) = *snrs
        .iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;

    snrs.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let median_snr = snrs[snrs.len() / 2].1;
    let excess_db = peak_snr_db - median_snr;
    if excess_db < 4.0 {
        return None;
    }
    // Compensate ~35-45% of excess peak conservatively so booms stay punchy without ringing.
    let cut = (excess_db * 0.4).clamp(1.5, 6.0);
    let recommended_gain_db = -(cut * 2.0).round() / 2.0;
    let recommended_q = if excess_db >= 10.0 { 2.2 } else { 1.8 };
    Some(SweepRecommendation {
        peak_hz,
        peak_snr_db,
        excess_db,
        recommended_gain_db,
        recommended_q,
    })
}

/// Direct Form II Transposed 2 kHz peaking biquad filter with cached coefficients.
#[derive(Debug, Clone, Copy)]
pub struct PeakingEq {
    z1: f64,
    z2: f64,
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    cached_freq: f64,
    cached_gain: f64,
    cached_q: f64,
}

impl Default for PeakingEq {
    fn default() -> Self {
        Self::new()
    }
}

impl PeakingEq {
    /// Creates an identity (unity-gain) peaking EQ filter.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            z1: 0.0,
            z2: 0.0,
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            cached_freq: 0.0,
            cached_gain: 0.0,
            cached_q: 0.0,
        }
    }

    /// Clears internal filter delay state.
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn update_coeffs(&mut self, cfg: EqConfig) {
        let freq = if cfg.freq_hz.is_finite() {
            cfg.freq_hz.clamp(30.0, 400.0)
        } else {
            65.0
        };
        let gain_db = if cfg.gain_db.is_finite() {
            cfg.gain_db.clamp(-12.0, 6.0)
        } else {
            0.0
        };
        let q = if cfg.q.is_finite() {
            cfg.q.clamp(0.5, 8.0)
        } else {
            2.0
        };
        if (freq - self.cached_freq).abs() < 1e-6
            && (gain_db - self.cached_gain).abs() < 1e-6
            && (q - self.cached_q).abs() < 1e-6
        {
            return;
        }
        self.cached_freq = freq;
        self.cached_gain = gain_db;
        self.cached_q = q;

        // RBJ Audio EQ Cookbook peaking EQ biquad normalized by a0.
        let a = 10.0_f64.powf(gain_db / 40.0);
        let omega = TAU * freq / SAMPLE_RATE_HZ;
        let alpha = omega.sin() / (2.0 * q);
        let cos_w = omega.cos();
        let inv_a0 = 1.0 / (1.0 + alpha / a);

        self.b0 = (1.0 + alpha * a) * inv_a0;
        self.b1 = (-2.0 * cos_w) * inv_a0;
        self.b2 = (1.0 - alpha * a) * inv_a0;
        self.a1 = (-2.0 * cos_w) * inv_a0;
        self.a2 = (1.0 - alpha / a) * inv_a0;
    }

    /// Processes a single sample through the peaking EQ when enabled and non-zero gain.
    pub fn process(&mut self, x: f64, cfg: EqConfig) -> f64 {
        let input = if x.is_finite() { x } else { 0.0 };
        if !cfg.enabled || cfg.gain_db.abs() < 0.05 {
            self.z1 = 0.0;
            self.z2 = 0.0;
            return input;
        }
        self.update_coeffs(cfg);
        let y = self.b0 * input + self.z1;
        let next_z1 = self.b1 * input - self.a1 * y + self.z2;
        let next_z2 = self.b2 * input - self.a2 * y;
        self.z1 = if next_z1.abs() < 1e-12 { 0.0 } else { next_z1 };
        self.z2 = if next_z2.abs() < 1e-12 { 0.0 } else { next_z2 };
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_gain_db(freq_hz: f64, cfg: EqConfig) -> f64 {
        let mut eq = PeakingEq::new();
        let mut out_sq = 0.0_f64;
        let mut in_sq = 0.0_f64;
        for n in 0..800_i32 {
            let x = (TAU * freq_hz * f64::from(n) / SAMPLE_RATE_HZ).sin() * 50.0;
            let y = eq.process(x, cfg);
            if n >= 400 {
                in_sq += x * x;
                out_sq += y * y;
            }
        }
        10.0 * (out_sq / in_sq).log10()
    }

    #[test]
    fn peaking_eq_attenuates_resonance_and_preserves_other_bands() {
        let cfg = EqConfig {
            enabled: true,
            freq_hz: 65.0,
            gain_db: -4.5,
            q: 2.0,
        };
        let at_f0 = measure_gain_db(65.0, cfg);
        let at_180 = measure_gain_db(180.0, cfg);
        assert!(
            (at_f0 - (-4.5)).abs() < 0.35,
            "expected -4.5 dB at 65 Hz, got {at_f0:.2}"
        );
        assert!(
            at_180.abs() < 0.4,
            "expected near 0 dB at 180 Hz, got {at_180:.2}"
        );

        let bypassed = measure_gain_db(65.0, EqConfig::default());
        assert!(bypassed.abs() < 1e-9);
    }

    #[test]
    fn resonance_analyzer_finds_apex6_peak_at_65hz() {
        let bands = [
            (30.0, 72.2),
            (40.0, 54.2),
            (55.0, 85.5),
            (65.0, 178.5),
            (75.0, 146.8),
            (100.0, 24.4),
            (150.0, 23.5),
        ];
        let rec = analyze_resonance_sweep(17.0, &bands).expect("clear peak");
        assert!((rec.peak_hz - 65.0).abs() < 1e-6);
        assert!(rec.excess_db > 6.0);
        assert!(rec.recommended_gain_db <= -1.5 && rec.recommended_gain_db >= -6.0);
    }
}
