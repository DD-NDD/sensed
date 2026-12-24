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
            let li = if left[i].is_finite() { left[i] } else { 0.0 };
            let ri = if right[i].is_finite() { right[i] } else { 0.0 };
            sum_sq += (li * li).max(ri * ri);
        }
        #[allow(clippy::cast_precision_loss)]
        let block_rms = (sum_sq / (n as f64)).sqrt();
        if block_rms >= 4.0 && block_rms.is_finite() {
            let rms_target = if cfg.rms_target.is_finite() {
                cfg.rms_target.clamp(10.0, VCM_CEILING)
            } else {
                65.0
            };
            let ratio = if cfg.target_ratio.is_finite() {
                cfg.target_ratio.clamp(0.15, 0.95)
            } else {
                0.55
            };
            let target = rms_target * ratio;
            let alpha = if block_rms > target {
                8.0 / 1200.0
            } else {
                8.0 / 4000.0
            };
            if self.has_active && self.active_rms.is_finite() {
                self.active_rms += alpha * (block_rms - self.active_rms);
            } else {
                self.active_rms = block_rms;
                self.has_active = true;
            }
            let min_g = if cfg.min_gain.is_finite() {
                cfg.min_gain.clamp(0.1, 4.0)
            } else {
                0.5
            };
            let max_g = if cfg.max_gain.is_finite() {
                cfg.max_gain.clamp(0.5, 6.0).max(min_g)
            } else {
                4.0_f64.max(min_g)
            };
            let desired = (target / (self.active_rms + 1.0)).clamp(min_g, max_g);
            let slew = if desired < self.gain {
                8.0 / 800.0
            } else {
                8.0 / 2500.0
            };
            if !self.gain.is_finite() {
                self.gain = 1.0;
            }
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
    /// Limits one 16-sample block of stereo grip samples with zero heap allocations
    /// and returns thermal limiter gain reduction in dB (`<= 0.0`, excluding trigger ducking).
    pub fn apply(
        &mut self,
        left: &[f64; 16],
        right: &[f64; 16],
        rms_target: f64,
        trigger_duck: f64,
        soft_knee: bool,
    ) -> ([i8; 16], [i8; 16], f64) {
        let alpha = 8.0 / 80.0;
        let target = if rms_target.is_finite() {
            rms_target.clamp(10.0, VCM_CEILING)
        } else {
            65.0
        };
        let duck = if trigger_duck.is_finite() {
            trigger_duck.clamp(0.1, 1.0)
        } else {
            1.0
        };
        let mut l_sq = 0.0;
        let mut r_sq = 0.0;
        for i in 0..16 {
            let l = if left[i].is_finite() {
                left[i] * duck
            } else {
                0.0
            };
            let r = if right[i].is_finite() {
                right[i] * duck
            } else {
                0.0
            };
            l_sq += l * l;
            r_sq += r * r;
        }
        if !self.left_rms_sq.is_finite() {
            self.left_rms_sq = 0.0;
        }
        if !self.right_rms_sq.is_finite() {
            self.right_rms_sq = 0.0;
        }
        self.left_rms_sq += alpha * (l_sq / 16.0 - self.left_rms_sq);
        self.right_rms_sq += alpha * (r_sq / 16.0 - self.right_rms_sq);
        // Flush subnormals to zero when idle.
        if self.left_rms_sq < 1e-12 {
            self.left_rms_sq = 0.0;
        }
        if self.right_rms_sq < 1e-12 {
            self.right_rms_sq = 0.0;
        }
        let l_rms = self.left_rms_sq.sqrt();
        let r_rms = self.right_rms_sq.sqrt();
        let therm_l = if l_rms > target {
            target / (l_rms + 1e-6)
        } else {
            1.0
        };
        let therm_r = if r_rms > target {
            target / (r_rms + 1e-6)
        } else {
            1.0
        };
        let l_gain = duck * therm_l;
        let r_gain = duck * therm_r;
        let min_therm = therm_l.min(therm_r);

        let mut out_l = [0_i8; 16];
        let mut out_r = [0_i8; 16];
        for i in 0..16 {
            let lv = if left[i].is_finite() {
                left[i] * l_gain
            } else {
                0.0
            };
            let rv = if right[i].is_finite() {
                right[i] * r_gain
            } else {
                0.0
            };
            if soft_knee {
                out_l[i] = soft_knee_clamp(lv);
                out_r[i] = soft_knee_clamp(rv);
            } else {
                #[allow(clippy::cast_possible_truncation)]
                {
                    out_l[i] = lv.round().clamp(-VCM_CEILING, VCM_CEILING) as i8;
                    out_r[i] = rv.round().clamp(-VCM_CEILING, VCM_CEILING) as i8;
                }
            }
        }
        let gr_db = if min_therm < 0.999 {
            20.0 * min_therm.max(1e-4).log10()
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
