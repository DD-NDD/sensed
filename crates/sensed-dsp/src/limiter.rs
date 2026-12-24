//! Floating-point anti-pumping Slow Makeup AGC, C1 `tanh` soft-knee limiter,
//! and stereo-linked sample-ramped RMS thermal limiter.

/// Absolute voice-coil ceiling used for continuous safety clamping.
pub const VCM_CEILING: f64 = 112.0;
/// Linear knee threshold (`75%` of [`VCM_CEILING`]).
pub const SOFT_KNEE_START: f64 = 84.0;
/// Lower RMS floor below which AGC never boosts (ignores faint ambient hum).
const AGC_NOISE_GATE_RMS: f64 = 8.0;
/// RMS level where AGC reaches full upward adaptation speed.
const AGC_FULL_ACTIVE_RMS: f64 = 20.0;
/// Stereo link ratio (`0.0` = unlinked, `1.0` = fully linked max L/R).
const THERMAL_STEREO_LINK: f64 = 0.65;

/// C1-continuous `tanh` soft-knee limiter mapping `[84, inf) -> [84, 112)`.
#[must_use]
pub fn soft_knee_clamp(value: f64) -> i8 {
    let shaped = soft_knee_shape(value);
    #[allow(clippy::cast_possible_truncation)]
    let out = shaped.round().clamp(-VCM_CEILING, VCM_CEILING) as i8;
    out
}

/// Floating-point C1-continuous `tanh` soft-knee shaping into `(-112, 112)`.
#[must_use]
pub fn soft_knee_shape(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let headroom = VCM_CEILING - SOFT_KNEE_START;
    let mag = value.abs();
    let shaped = if mag <= SOFT_KNEE_START {
        mag
    } else {
        SOFT_KNEE_START + headroom * ((mag - SOFT_KNEE_START) / headroom).tanh()
    };
    if value < 0.0 { -shaped } else { shaped }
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

/// Dual-time-constant Slow Makeup AGC with soft noise gating and fast peak-guard
/// pullback so ambient hum never pumps gain before sudden explosions/gunshots.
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
        let mut sum_mean_sq = 0.0;
        let mut sum_max_sq = 0.0;
        let mut peak = 0.0_f64;
        for i in 0..n {
            let li = if left[i].is_finite() { left[i] } else { 0.0 };
            let ri = if right[i].is_finite() { right[i] } else { 0.0 };
            let l2 = li * li;
            let r2 = ri * ri;
            sum_mean_sq += f64::midpoint(l2, r2);
            sum_max_sq += l2.max(r2);
            peak = peak.max(li.abs()).max(ri.abs());
        }
        // Hybrid stereo RMS resists single-side glitches while tracking real energy.
        #[allow(clippy::cast_precision_loss)]
        let block_rms = ((0.5 * sum_mean_sq + 0.5 * sum_max_sq) / (n as f64)).sqrt();
        if !block_rms.is_finite() {
            return self.gain;
        }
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
        let target = rms_target * ratio;

        if !self.gain.is_finite() {
            self.gain = 1.0;
        }

        // Soft activity gate prevents low ambient hum from pumping gain to max.
        let activity_weight = if block_rms <= AGC_NOISE_GATE_RMS {
            0.0
        } else if block_rms >= AGC_FULL_ACTIVE_RMS {
            1.0
        } else {
            (block_rms - AGC_NOISE_GATE_RMS) / (AGC_FULL_ACTIVE_RMS - AGC_NOISE_GATE_RMS)
        };

        let hot_transient = block_rms > target * 1.5 || peak * self.gain > VCM_CEILING * 0.95;
        if activity_weight > 0.0 || hot_transient {
            let alpha = if block_rms > target {
                8.0 / 1200.0
            } else {
                (8.0 / 4000.0) * activity_weight
            };
            if self.has_active && self.active_rms.is_finite() {
                self.active_rms += alpha * (block_rms - self.active_rms);
            } else {
                self.active_rms = block_rms;
                self.has_active = true;
            }
            let desired = (target / (self.active_rms + 1.0)).clamp(min_g, max_g);
            let slew = if hot_transient && desired < self.gain {
                8.0 / 160.0
            } else if desired < self.gain {
                8.0 / 800.0
            } else {
                (8.0 / 2500.0) * activity_weight
            };
            self.gain += slew * (desired - self.gain);
        }
        self.gain
    }
}

/// Output of one stereo-linked thermal + soft-knee limiter pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimiterOutput {
    /// Limited left grip samples (`-112..=112`).
    pub left: [i8; 16],
    /// Limited right grip samples (`-112..=112`).
    pub right: [i8; 16],
    /// Thermal RMS gain reduction in dB (`<= 0.0`).
    pub thermal_gr_db: f64,
    /// Soft-knee peak gain reduction in dB (`<= 0.0`).
    pub peak_gr_db: f64,
    /// Number of channel samples exceeding [`SOFT_KNEE_START`] (out of 32).
    pub soft_knee_hits: u32,
}

impl LimiterOutput {
    /// Combined worst-case gain reduction in dB (`<= 0.0`).
    #[must_use]
    pub fn total_gr_db(&self) -> f64 {
        self.thermal_gr_db + self.peak_gr_db
    }
}

/// Stereo-linked exponential RMS thermal limiter (`tau ~ 80 ms`) with per-sample
/// gain ramping and peak soft-knee telemetry.
#[derive(Debug, Clone)]
pub struct RmsThermalLimiter {
    left_rms_sq: f64,
    right_rms_sq: f64,
    prev_l_gain: f64,
    prev_r_gain: f64,
}

impl Default for RmsThermalLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RmsThermalLimiter {
    /// Creates a zero-initialized stereo-linked thermal limiter.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            left_rms_sq: 0.0,
            right_rms_sq: 0.0,
            prev_l_gain: 1.0,
            prev_r_gain: 1.0,
        }
    }

    fn clamp_sample(val: f64, soft_knee: bool, hits: &mut u32, min_ratio: &mut f64) -> i8 {
        let mag = val.abs();
        let shaped = if soft_knee {
            let s = soft_knee_shape(val);
            if mag > SOFT_KNEE_START {
                *hits += 1;
                *min_ratio = min_ratio.min(s.abs() / mag);
            }
            s
        } else {
            if mag > VCM_CEILING {
                *hits += 1;
                *min_ratio = min_ratio.min(VCM_CEILING / mag);
            }
            val
        };
        #[allow(clippy::cast_possible_truncation)]
        let out = shaped.round().clamp(-VCM_CEILING, VCM_CEILING) as i8;
        out
    }

    /// Limits one 16-sample stereo grip block with zero heap allocations.
    #[allow(clippy::similar_names, clippy::too_many_lines)]
    pub fn apply(
        &mut self,
        left: &[f64; 16],
        right: &[f64; 16],
        rms_target: f64,
        trigger_duck: f64,
        soft_knee: bool,
    ) -> LimiterOutput {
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
        let max_rms = l_rms.max(r_rms);
        let eff_l_rms = l_rms * (1.0 - THERMAL_STEREO_LINK) + max_rms * THERMAL_STEREO_LINK;
        let eff_r_rms = r_rms * (1.0 - THERMAL_STEREO_LINK) + max_rms * THERMAL_STEREO_LINK;

        let therm_l = if eff_l_rms > target {
            target / (eff_l_rms + 1e-6)
        } else {
            1.0
        };
        let therm_r = if eff_r_rms > target {
            target / (eff_r_rms + 1e-6)
        } else {
            1.0
        };
        let target_l_gain = duck * therm_l;
        let target_r_gain = duck * therm_r;
        let min_therm = therm_l.min(therm_r);

        let start_l = if self.prev_l_gain.is_finite() {
            self.prev_l_gain
        } else {
            target_l_gain
        };
        let start_r = if self.prev_r_gain.is_finite() {
            self.prev_r_gain
        } else {
            target_r_gain
        };
        self.prev_l_gain = target_l_gain;
        self.prev_r_gain = target_r_gain;

        let mut out_l = [0_i8; 16];
        let mut out_r = [0_i8; 16];
        let mut soft_knee_hits = 0_u32;
        let mut min_peak_ratio = 1.0_f64;

        for i in 0..16 {
            #[allow(clippy::cast_precision_loss)]
            let t = f64::from(u8::try_from(i).unwrap_or(15) + 1) / 16.0;
            let lg = start_l + (target_l_gain - start_l) * t;
            let rg = start_r + (target_r_gain - start_r) * t;
            let lv = if left[i].is_finite() {
                left[i] * lg
            } else {
                0.0
            };
            let rv = if right[i].is_finite() {
                right[i] * rg
            } else {
                0.0
            };
            out_l[i] = Self::clamp_sample(lv, soft_knee, &mut soft_knee_hits, &mut min_peak_ratio);
            out_r[i] = Self::clamp_sample(rv, soft_knee, &mut soft_knee_hits, &mut min_peak_ratio);
        }
        let thermal_gr_db = if min_therm < 0.999 {
            20.0 * min_therm.max(1e-4).log10()
        } else {
            0.0
        };
        let peak_gr_db = if min_peak_ratio < 0.999 {
            20.0 * min_peak_ratio.max(1e-4).log10()
        } else {
            0.0
        };
        LimiterOutput {
            left: out_l,
            right: out_r,
            thermal_gr_db,
            peak_gr_db,
            soft_knee_hits,
        }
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
    fn agc_boosts_quiet_foreground_and_ignores_ambient_hum() {
        let mut agc = SlowMakeupAgc::new();
        let cfg = AgcConfig::default();
        let silence = [0.0; 16];
        assert!((agc.update(&silence, &silence, cfg) - 1.0).abs() < 1e-9);

        // Ambient hum (~7.0 RMS) must NOT pump gain upward.
        let ambient = [7.0; 16];
        for _ in 0..500 {
            agc.update(&ambient, &ambient, cfg);
        }
        assert!(
            (agc.gain() - 1.0).abs() < 1e-6,
            "ambient hum pumped AGC to {}",
            agc.gain()
        );

        // Quiet foreground (15.0 RMS) still receives smooth makeup boost.
        let quiet = [15.0; 16];
        for _ in 0..80 {
            agc.update(&quiet, &quiet, cfg);
        }
        assert!(agc.gain() > 1.2 && agc.gain() <= cfg.max_gain);
    }

    #[test]
    fn limiter_reports_soft_knee_and_links_stereo_thermals() {
        let mut lim = RmsThermalLimiter::default();
        let hot_l = [110.0; 16];
        let warm_r = [40.0; 16];
        let mut out = lim.apply(&hot_l, &warm_r, 60.0, 1.0, true);
        for _ in 0..20 {
            out = lim.apply(&hot_l, &warm_r, 60.0, 1.0, true);
        }
        assert!(out.thermal_gr_db < -1.0);
        assert!(out.total_gr_db() <= out.thermal_gr_db);

        let mut peak_lim = RmsThermalLimiter::default();
        let spike = [130.0; 16];
        let p_out = peak_lim.apply(&spike, &spike, 112.0, 1.0, true);
        assert!(p_out.soft_knee_hits > 0);
        assert!(p_out.peak_gr_db < -0.5);
    }
}
