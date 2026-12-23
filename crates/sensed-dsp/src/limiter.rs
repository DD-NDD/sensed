//! Floating-point Slow Makeup AGC, C1 `tanh` soft-knee limiter, and RMS thermal limiter.

/// Absolute voice-coil ceiling used for continuous safety clamping.
pub const VCM_CEILING: f64 = 112.0;
/// Linear knee threshold (`75%` of [`VCM_CEILING`]).
pub const SOFT_KNEE_START: f64 = 84.0;

/// C1-continuous `tanh` soft-knee limiter mapping `[84, inf) -> [84, 112)`.
#[must_use]
pub fn soft_knee_clamp(value: f64) -> i8 {
    let headroom = VCM_CEILING - SOFT_KNEE_START;
    let mag = value.abs();
    let shaped = if mag <= SOFT_KNEE_START {
        mag
    } else {
        SOFT_KNEE_START + headroom * ((mag - SOFT_KNEE_START) / headroom).tanh()
    };
    let signed = if value < 0.0 { -shaped } else { shaped };
    #[allow(clippy::cast_possible_truncation)]
    let out = signed.round().clamp(-VCM_CEILING, VCM_CEILING) as i8;
    out
}

/// Configuration for [`SlowMakeupAgc`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgcConfig {
    /// Whether dynamic gain adjustment is active.
    pub enabled: bool,
    /// Minimum allowed makeup multiplier.
    pub min_gain: f64,
    /// Maximum allowed makeup multiplier.
    pub max_gain: f64,
    /// Fraction of `rms_target` that active blocks aim toward.
    pub target_ratio: f64,
    /// RMS thermal ceiling (`10.0..=112.0`).
    pub rms_target: f64,
}

impl Default for AgcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_gain: 0.5,
            max_gain: 4.0,
            target_ratio: 0.55,
            rms_target: 85.0,
        }
    }
}

/// Dual-time-constant Slow Makeup AGC operating on floating-point samples
/// prior to `i8` quantization so quiet sub-LSB textures are preserved.
#[derive(Debug, Clone)]
pub struct SlowMakeupAgc {
    active_rms: f64,
    has_active: bool,
    gain: f64,
}

impl Default for SlowMakeupAgc {
    fn default() -> Self {
        Self::new()
    }
}

impl SlowMakeupAgc {
    /// Creates an AGC initialized to unity gain (`1.0`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_rms: 0.0,
            has_active: false,
            gain: 1.0,
        }
    }

    /// Returns the current live makeup gain multiplier.
    #[must_use]
    pub const fn gain(&self) -> f64 {
        self.gain
    }

    /// Updates gain from one 8 ms stereo block of pre-quantization floating-point samples.
    pub fn update(&mut self, left: &[f64], right: &[f64], cfg: AgcConfig) -> f64 {
        if !cfg.enabled {
            self.gain = 1.0;
            self.has_active = false;
            return 1.0;
        }
        let n = left.len().min(right.len());
        if n == 0 {
            return self.gain;
        }
        let mut sum_sq = 0.0;
        for i in 0..n {
            sum_sq += (left[i] * left[i]).max(right[i] * right[i]);
        }
        #[allow(clippy::cast_precision_loss)]
        let block_rms = (sum_sq / (n as f64)).sqrt();
        if block_rms >= 4.0 {
            let target =
                cfg.rms_target.clamp(10.0, VCM_CEILING) * cfg.target_ratio.clamp(0.15, 0.95);
            let alpha = if block_rms > target {
                8.0 / 1200.0
            } else {
                8.0 / 4000.0
            };
            if self.has_active {
                self.active_rms += alpha * (block_rms - self.active_rms);
            } else {
                self.active_rms = block_rms;
                self.has_active = true;
            }
            let min_g = cfg.min_gain.clamp(0.1, 4.0);
            let max_g = cfg.max_gain.clamp(0.5, 6.0).max(min_g);
            let desired = (target / (self.active_rms + 1.0)).clamp(min_g, max_g);
            let slew = if desired < self.gain {
                8.0 / 800.0
            } else {
                8.0 / 2500.0
            };
            self.gain += slew * (desired - self.gain);
        }
        self.gain
    }
}

/// Per-grip exponential RMS thermal limiter (`tau ~ 80 ms` per 8 ms tick).
#[derive(Debug, Clone, Default)]
pub struct RmsThermalLimiter {
    left_rms_sq: f64,
    right_rms_sq: f64,
}

impl RmsThermalLimiter {
    /// Limits one block of stereo grip samples in place and returns peak gain reduction in dB (`<= 0.0`).
    pub fn apply(
        &mut self,
        left: &mut [f64],
        right: &mut [f64],
        rms_target: f64,
        trigger_duck: f64,
        soft_knee: bool,
    ) -> (Vec<i8>, Vec<i8>, f64) {
        let n = left.len().min(right.len());
        let alpha = 8.0 / 80.0;
        let target = rms_target.clamp(10.0, VCM_CEILING);
        let duck = trigger_duck.clamp(0.1, 1.0);
        let mut l_sq = 0.0;
        let mut r_sq = 0.0;
        for i in 0..n {
            let l = left[i] * duck;
            let r = right[i] * duck;
            l_sq += l * l;
            r_sq += r * r;
        }
        #[allow(clippy::cast_precision_loss)]
        let denom = n.max(1) as f64;
        self.left_rms_sq += alpha * (l_sq / denom - self.left_rms_sq);
        self.right_rms_sq += alpha * (r_sq / denom - self.right_rms_sq);
        let l_rms = self.left_rms_sq.max(0.0).sqrt();
        let r_rms = self.right_rms_sq.max(0.0).sqrt();
        let l_gain = duck
            * if l_rms > target {
                target / (l_rms + 1e-6)
            } else {
                1.0
            };
        let r_gain = duck
            * if r_rms > target {
                target / (r_rms + 1e-6)
            } else {
                1.0
            };
        let min_gain = l_gain.min(r_gain);

        let mut out_l = Vec::with_capacity(n);
        let mut out_r = Vec::with_capacity(n);
        for i in 0..n {
            let lv = left[i] * l_gain;
            let rv = right[i] * r_gain;
            if soft_knee {
                out_l.push(soft_knee_clamp(lv));
                out_r.push(soft_knee_clamp(rv));
            } else {
                #[allow(clippy::cast_possible_truncation)]
                {
                    out_l.push(lv.round().clamp(-VCM_CEILING, VCM_CEILING) as i8);
                    out_r.push(rv.round().clamp(-VCM_CEILING, VCM_CEILING) as i8);
                }
            }
        }
        let gr_db = if min_gain < 0.999 {
            20.0 * min_gain.max(1e-4).log10()
        } else {
            0.0
        };
        (out_l, out_r, gr_db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_knee_is_linear_below_84_and_smooth_above() {
        assert_eq!(soft_knee_clamp(0.0), 0);
        assert_eq!(soft_knee_clamp(50.0), 50);
        assert_eq!(soft_knee_clamp(-84.0), -84);
        let above = soft_knee_clamp(112.0);
        assert!(above > 95 && above < 112);
        assert_eq!(soft_knee_clamp(500.0), 112);
        assert_eq!(soft_knee_clamp(-500.0), -112);
    }

    #[test]
    fn agc_boosts_quiet_and_ignores_silence() {
        let mut agc = SlowMakeupAgc::new();
        let cfg = AgcConfig::default();
        let silence = [0.0; 16];
        assert!((agc.update(&silence, &silence, cfg) - 1.0).abs() < 1e-9);

        let quiet = [15.0; 16];
        for _ in 0..80 {
            agc.update(&quiet, &quiet, cfg);
        }
        assert!(agc.gain() > 1.2 && agc.gain() <= cfg.max_gain);
    }
}
