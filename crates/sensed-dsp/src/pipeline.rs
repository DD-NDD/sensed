//! Unified 2 kHz DSP v2 haptic mixing, anti-pumping AGC, stereo-linked thermal limiting,
//! per-sample smoothing, click-free trigger crossfading, and underrun tail decay.

use crate::arbiter::{ArbiterInput, DualPolicy, TriggerArbiter};
use crate::eq::{EqConfig, PeakingEq};
use crate::limiter::{AgcConfig, RmsThermalLimiter, SlowMakeupAgc, soft_knee_clamp};
use crate::shaper::{ShaperConfig, ShaperSide, TransientShaper};
use sensed_core::{HapticBlock2k, MotorFrame, MotorSubframe, TriggerRoute};

const LEFT_GRIP_SHAPER: ShaperSide = ShaperSide {
    attack_ms: 3.0,
    release_ms: 10.0,
    primary_hz: 60.0,
    primary_weight: 0.60,
    harmonic_hz: 90.0,
    harmonic_weight: 0.40,
};

const RIGHT_GRIP_SHAPER: ShaperSide = ShaperSide {
    attack_ms: 1.0,
    release_ms: 5.0,
    primary_hz: 80.0,
    primary_weight: 0.55,
    harmonic_hz: 150.0,
    harmonic_weight: 0.45,
};

/// Per-sample exponential decay used during PCM underruns (`0.84` per 0.5 ms sample).
const UNDERRUN_SAMPLE_DECAY: f64 = 0.84;
/// Number of samples (`2 ms @ 2 kHz`) to crossfade when PCM resumes after an underrun.
const RECOVERY_FADE_SAMPLES: usize = 4;
/// Number of samples (`4 ms @ 2 kHz`) to ramp in after a `Left <-> Right` route flip.
const ROUTE_CROSSFADE_SAMPLES: usize = 8;

/// Runtime tuning snapshot applied to each 8 ms DSP tick.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct PipelineConfig {
    /// Linear gain multiplier for PCM haptics (`0.0..=3.0`).
    pub pcm_scale: f64,
    /// Linear gain multiplier for classic rumble (`0.0..=3.0`).
    pub rumble_scale: f64,
    /// Mix classic rumble on top of active PCM rather than masking it.
    pub mix_rumble_with_pcm: bool,
    /// Trigger-active grip duck multiplier (`0.1..=1.0`, `1.0` = no ducking).
    pub grip_trigger_duck: f64,
    /// Use C1 `tanh` soft-knee clamping into `[-112, 112]`.
    pub soft_knee_limiter: bool,
    /// Dual-trigger arbitration policy.
    pub dual_policy: DualPolicy,
    /// Slow Makeup AGC configuration.
    pub agc: AgcConfig,
    /// Dual-harmonic transient shaper configuration.
    pub shaper: ShaperConfig,
    /// Optional peaking EQ compensating physical VCM chassis resonance.
    pub eq: EqConfig,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            pcm_scale: 1.0,
            rumble_scale: 1.0,
            mix_rumble_with_pcm: true,
            grip_trigger_duck: 1.0,
            soft_knee_limiter: true,
            dual_policy: DualPolicy::Priority,
            agc: AgcConfig::default(),
            shaper: ShaperConfig::default(),
            eq: EqConfig::default(),
        }
    }
}

/// Cumulative zero-alloc session telemetry collected across DSP ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DspTelemetry {
    /// Total 8 ms ticks processed.
    pub ticks: u64,
    /// Ticks where PCM audio was absent while an underrun tail was decaying.
    pub underrun_ticks: u64,
    /// Total grip channel samples that entered the soft-knee/ceiling region.
    pub soft_knee_hits: u64,
    /// Total grip channel samples processed (`32 * ticks`).
    pub total_grip_samples: u64,
    /// Worst combined limiter gain reduction observed in dB (`<= 0.0`).
    pub peak_gr_db: f64,
    /// Worst thermal RMS gain reduction observed in dB (`<= 0.0`).
    pub peak_thermal_gr_db: f64,
    /// Sum of AGC gain values for computing session average.
    pub agc_gain_sum: f64,
    /// Peak AGC gain observed during the session.
    pub agc_gain_max: f64,
}

impl DspTelemetry {
    /// Average AGC gain across processed ticks (`1.0` if no ticks processed).
    #[must_use]
    pub fn avg_agc_gain(&self) -> f64 {
        if self.ticks == 0 {
            1.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            {
                self.agc_gain_sum / (self.ticks as f64)
            }
        }
    }

    /// Percentage of grip samples touching the soft-knee/ceiling region.
    #[must_use]
    pub fn soft_knee_pct(&self) -> f64 {
        if self.total_grip_samples == 0 {
            0.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            {
                (self.soft_knee_hits as f64) * 100.0 / (self.total_grip_samples as f64)
            }
        }
    }
}

/// Output telemetry produced by one 8 ms [`HapticsPipeline::render_pair`] tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickResult {
    /// First 4 ms half-frame (`subframes[0..8]`).
    pub first_half: MotorFrame,
    /// Second 4 ms half-frame (`subframes[8..16]`).
    pub second_half: MotorFrame,
    /// Current live AGC multiplier.
    pub auto_pcm_gain: f64,
    /// Combined peak limiter gain reduction in dB (`<= 0.0`).
    pub limiter_gr_db: f64,
    /// Thermal RMS gain reduction in dB (`<= 0.0`).
    pub thermal_gr_db: f64,
    /// Soft-knee peak gain reduction in dB (`<= 0.0`).
    pub peak_gr_db: f64,
    /// Grip channel samples exceeding soft-knee threshold this tick (out of 32).
    pub soft_knee_hits: u32,
}

/// Stateful 8 ms DSP v2 haptic synthesis pipeline combining PCM, rumble, triggers,
/// per-sample smoothing, and protection stages.
#[derive(Debug, Clone)]
pub struct HapticsPipeline {
    agc: SlowMakeupAgc,
    limiter: RmsThermalLimiter,
    arbiter: TriggerArbiter,
    left_shaper: TransientShaper,
    right_shaper: TransientShaper,
    eq_left: PeakingEq,
    eq_right: PeakingEq,
    tail_l: f64,
    tail_r: f64,
    in_underrun: bool,
    prev_agc_gain: f64,
    prev_duck: f64,
    prev_route: TriggerRoute,
    prev_trig_last: i8,
    telemetry: DspTelemetry,
}

impl Default for HapticsPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl HapticsPipeline {
    /// Creates a new pipeline initialized at unity gain.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            agc: SlowMakeupAgc::new(),
            limiter: RmsThermalLimiter::new(),
            arbiter: TriggerArbiter::new(),
            left_shaper: TransientShaper::new(),
            right_shaper: TransientShaper::new(),
            eq_left: PeakingEq::new(),
            eq_right: PeakingEq::new(),
            tail_l: 0.0,
            tail_r: 0.0,
            in_underrun: false,
            prev_agc_gain: 1.0,
            prev_duck: 1.0,
            prev_route: TriggerRoute::Mute,
            prev_trig_last: 0,
            telemetry: DspTelemetry {
                ticks: 0,
                underrun_ticks: 0,
                soft_knee_hits: 0,
                total_grip_samples: 0,
                peak_gr_db: 0.0,
                peak_thermal_gr_db: 0.0,
                agc_gain_sum: 0.0,
                agc_gain_max: 0.0,
            },
        }
    }

    /// Returns cumulative DSP session telemetry.
    #[must_use]
    pub const fn telemetry(&self) -> DspTelemetry {
        self.telemetry
    }

    /// Resets cumulative DSP session telemetry counters.
    pub fn reset_telemetry(&mut self) {
        self.telemetry = DspTelemetry::default();
    }

    fn resolve_pcm_block(
        &mut self,
        waveform: Option<&HapticBlock2k>,
        pcm_scale: f64,
    ) -> ([f64; 16], [f64; 16], bool, bool) {
        let mut pcm_l = [0.0_f64; 16];
        let mut pcm_r = [0.0_f64; 16];
        let mut has_pcm = false;
        let mut underrun_tail_active = false;

        if let Some(block) = waveform {
            let p_scale = if pcm_scale.is_finite() {
                pcm_scale.clamp(0.0, 3.0)
            } else {
                1.0
            };
            let scale = (127.0 / 32768.0) * p_scale;
            for i in 0..16 {
                let mut lv = f64::from(block.left[i]) * scale;
                let mut rv = f64::from(block.right[i]) * scale;
                if self.in_underrun && i < RECOVERY_FADE_SAMPLES {
                    #[allow(clippy::cast_precision_loss)]
                    let mix = (i as f64 + 1.0) / (RECOVERY_FADE_SAMPLES as f64);
                    lv = self.tail_l * (1.0 - mix) + lv * mix;
                    rv = self.tail_r * (1.0 - mix) + rv * mix;
                }
                pcm_l[i] = lv;
                pcm_r[i] = rv;
                if block.left[i] != 0 || block.right[i] != 0 {
                    has_pcm = true;
                }
            }
            self.tail_l = pcm_l[15];
            self.tail_r = pcm_r[15];
            self.in_underrun = false;
        } else if self.tail_l.abs() > 0.25 || self.tail_r.abs() > 0.25 {
            // Phase-coherent exponential tail fade eliminates repeating-block buzz.
            underrun_tail_active = true;
            self.in_underrun = true;
            for i in 0..16 {
                self.tail_l *= UNDERRUN_SAMPLE_DECAY;
                self.tail_r *= UNDERRUN_SAMPLE_DECAY;
                pcm_l[i] = self.tail_l;
                pcm_r[i] = self.tail_r;
            }
            if self.tail_l.abs() <= 0.25 {
                self.tail_l = 0.0;
            }
            if self.tail_r.abs() <= 0.25 {
                self.tail_r = 0.0;
            }
            has_pcm = true;
        } else {
            self.tail_l = 0.0;
            self.tail_r = 0.0;
            self.in_underrun = true;
        }

        (pcm_l, pcm_r, has_pcm, underrun_tail_active)
    }

    fn build_half_frame(
        trig: [i8; 16],
        clamped_l: &[i8; 16],
        clamped_r: &[i8; 16],
        start: usize,
        route: TriggerRoute,
        enable_trigger: bool,
        enable_grips: bool,
    ) -> MotorFrame {
        let mut subframes = [MotorSubframe::default(); 8];
        for (i, slot) in subframes.iter_mut().enumerate() {
            *slot = MotorSubframe {
                trigger: trig[start + i],
                left_grip: clamped_l[start + i],
                right_grip: clamped_r[start + i],
            };
        }
        MotorFrame {
            subframes,
            route,
            enable_trigger,
            enable_grips,
        }
    }

    /// Processes one 8 ms tick into two 4 ms [`MotorFrame`] packets for 2 kHz output.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn render_pair(
        &mut self,
        cfg: &PipelineConfig,
        waveform: Option<&HapticBlock2k>,
        rumble_low: u8,
        rumble_high: u8,
        left_trigger: [i8; 16],
        right_trigger: [i8; 16],
        left_burst: bool,
        right_burst: bool,
    ) -> TickResult {
        let (pcm_l, pcm_r, has_pcm, underrun_tail) =
            self.resolve_pcm_block(waveform, cfg.pcm_scale);
        let agc_gain = if waveform.is_some() {
            self.agc.update(&pcm_l, &pcm_r, cfg.agc)
        } else {
            self.agc.gain()
        };
        let start_agc = if self.prev_agc_gain.is_finite() {
            self.prev_agc_gain
        } else {
            agc_gain
        };
        self.prev_agc_gain = agc_gain;

        let r_scale = if cfg.rumble_scale.is_finite() {
            cfg.rumble_scale.clamp(0.0, 3.0)
        } else {
            1.0
        };
        let tex_l = self.left_shaper.render_block(
            f64::from(rumble_low) / 255.0,
            cfg.shaper,
            LEFT_GRIP_SHAPER,
        );
        let tex_r = self.right_shaper.render_block(
            f64::from(rumble_high) / 255.0,
            cfg.shaper,
            RIGHT_GRIP_SHAPER,
        );

        let left_active = left_trigger.iter().any(|&s| s != 0);
        let right_active = right_trigger.iter().any(|&s| s != 0);
        let raw_duck = if left_active || right_active {
            cfg.grip_trigger_duck
        } else {
            1.0
        };
        let duck = if raw_duck.is_finite() {
            raw_duck.clamp(0.1, 1.0)
        } else {
            1.0
        };
        let start_duck = if self.prev_duck.is_finite() {
            self.prev_duck
        } else {
            duck
        };
        self.prev_duck = duck;

        // Per-sample ramping for both AGC gain and trigger duck removes block-boundary pops.
        // Apply r_scale after the shaper so rumble_scale > 1.0 is not clipped at 1.0 before gamma.
        let mut grip_l = [0.0_f64; 16];
        let mut grip_r = [0.0_f64; 16];
        let add_tex = cfg.mix_rumble_with_pcm || !has_pcm;
        for i in 0..16 {
            let t = f64::from(u8::try_from(i).unwrap_or(15) + 1) / 16.0;
            let g = start_agc + (agc_gain - start_agc) * t;
            let d = start_duck + (duck - start_duck) * t;
            let tl = if add_tex { tex_l[i] * r_scale } else { 0.0 };
            let tr = if add_tex { tex_r[i] * r_scale } else { 0.0 };
            grip_l[i] = self.eq_left.process((pcm_l[i] * g + tl) * d, cfg.eq);
            grip_r[i] = self.eq_right.process((pcm_r[i] * g + tr) * d, cfg.eq);
        }

        // Duck is already smoothly applied sample-by-sample above, so pass 1.0 here.
        let lim = self.limiter.apply(
            &grip_l,
            &grip_r,
            cfg.agc.rms_target,
            1.0,
            cfg.soft_knee_limiter,
        );

        let decision = self.arbiter.decide(
            cfg.dual_policy,
            ArbiterInput {
                left_active,
                right_active,
                identical: left_active && right_active && left_trigger == right_trigger,
                left_burst,
                right_burst,
            },
        );
        let route_flipped = self.prev_route.is_single_side()
            && decision.route.is_single_side()
            && self.prev_route != decision.route;

        let mut trig = [0_i8; 16];
        let prev_end = f64::from(self.prev_trig_last);
        for (i, slot) in trig.iter_mut().enumerate() {
            let mixed = f64::from(left_trigger[i]) * f64::from(decision.left_weight)
                + f64::from(right_trigger[i]) * f64::from(decision.right_weight);
            let shaped = if route_flipped && i < ROUTE_CROSSFADE_SAMPLES {
                let step = f64::from(u8::try_from(i).unwrap_or(7) + 1);
                if i < 4 {
                    // Cosine fade-out of previous side to zero before switching polarity.
                    prev_end * (1.0 - step / 4.0)
                } else {
                    // Fade-in of new side from zero over samples 4..8.
                    mixed * ((step - 4.0) / 4.0)
                }
            } else {
                mixed
            };
            *slot = soft_knee_clamp(shaped);
        }
        self.prev_trig_last = trig[15];
        self.prev_route = decision.route;

        let enable_trigger = trig.iter().any(|&s| s != 0);
        let enable_grips = lim.left.iter().any(|&s| s != 0) || lim.right.iter().any(|&s| s != 0);

        let total_gr_db = lim.total_gr_db();
        self.telemetry.ticks += 1;
        if underrun_tail {
            self.telemetry.underrun_ticks += 1;
        }
        self.telemetry.soft_knee_hits += u64::from(lim.soft_knee_hits);
        self.telemetry.total_grip_samples += 32;
        self.telemetry.peak_gr_db = self.telemetry.peak_gr_db.min(total_gr_db);
        self.telemetry.peak_thermal_gr_db =
            self.telemetry.peak_thermal_gr_db.min(lim.thermal_gr_db);
        self.telemetry.agc_gain_sum += agc_gain;
        self.telemetry.agc_gain_max = self.telemetry.agc_gain_max.max(agc_gain);

        TickResult {
            first_half: Self::build_half_frame(
                trig,
                &lim.left,
                &lim.right,
                0,
                decision.route,
                enable_trigger,
                enable_grips,
            ),
            second_half: Self::build_half_frame(
                trig,
                &lim.left,
                &lim.right,
                8,
                decision.route,
                enable_trigger,
                enable_grips,
            ),
            auto_pcm_gain: agc_gain,
            limiter_gr_db: total_gr_db,
            thermal_gr_db: lim.thermal_gr_db,
            peak_gr_db: lim.peak_gr_db,
            soft_knee_hits: lim.soft_knee_hits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_fades_on_underrun_and_mixes_rumble_with_pcm() {
        let mut pipe = HapticsPipeline::new();
        let cfg = PipelineConfig::default();
        let block = HapticBlock2k {
            sequence: 1,
            left: [12000; 16],
            right: [-12000; 16],
        };
        let t1 = pipe.render_pair(&cfg, Some(&block), 0, 0, [0; 16], [0; 16], false, false);
        assert!(t1.first_half.enable_grips);
        let p_end = t1.second_half.subframes[7].left_grip.unsigned_abs();
        let t2 = pipe.render_pair(&cfg, None, 0, 0, [0; 16], [0; 16], false, false);
        let p_tail0 = t2.first_half.subframes[0].left_grip.unsigned_abs();
        let p_tail7 = t2.first_half.subframes[7].left_grip.unsigned_abs();
        assert!(
            p_tail0 > 0 && p_tail0 < p_end && p_tail7 < p_tail0,
            "expected smooth monotonic tail fade: end={p_end}, t0={p_tail0}, t7={p_tail7}"
        );
        assert_eq!(pipe.telemetry().underrun_ticks, 1);

        // Quiet PCM must NOT mask strong classic rumble when mix_rumble_with_pcm = true.
        let quiet = HapticBlock2k {
            sequence: 2,
            left: [400; 16],
            right: [400; 16],
        };
        let t3 = pipe.render_pair(&cfg, Some(&quiet), 220, 220, [0; 16], [0; 16], false, false);
        let peak = t3
            .first_half
            .subframes
            .iter()
            .map(|s| s.left_grip.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 20, "expected mixed rumble recoil, got {peak}");
    }

    #[test]
    fn route_flip_ramps_smoothly_and_weighted_mix_avoids_hard_clip() {
        let mut pipe = HapticsPipeline::new();
        let pri = PipelineConfig {
            dual_policy: DualPolicy::Priority,
            ..PipelineConfig::default()
        };
        let _ = pipe.render_pair(&pri, None, 0, 0, [90; 16], [-90; 16], true, false);
        let r2 = pipe.render_pair(&pri, None, 0, 0, [90; 16], [-90; 16], false, true);
        let step = (i32::from(r2.first_half.subframes[0].trigger) - 90).abs();
        assert!(
            step <= 30 && r2.first_half.subframes[3].trigger == 0,
            "expected smooth route flip crossfade through zero: step={step}, s3={}",
            r2.first_half.subframes[3].trigger
        );

        let mut mix_pipe = HapticsPipeline::new();
        let mix_cfg = PipelineConfig {
            dual_policy: DualPolicy::WeightedMix,
            ..PipelineConfig::default()
        };
        let rm = mix_pipe.render_pair(&mix_cfg, None, 0, 0, [110; 16], [105; 16], true, false);
        assert!(
            rm.first_half
                .subframes
                .iter()
                .all(|s| s.trigger.unsigned_abs() < 127),
            "weighted mix should not hard-clip to 127"
        );
    }

    #[test]
    fn rumble_scale_above_one_boosts_strong_recoil() {
        let measure_rms = |scale: f64| -> f64 {
            let mut pipe = HapticsPipeline::new();
            let cfg = PipelineConfig {
                rumble_scale: scale,
                agc: crate::limiter::AgcConfig {
                    rms_target: 100.0,
                    ..crate::limiter::AgcConfig::default()
                },
                ..PipelineConfig::default()
            };
            let mut sum_sq = 0.0_f64;
            for _ in 0..4 {
                let r = pipe.render_pair(&cfg, None, 199, 249, [0; 16], [0; 16], false, false);
                for s in r
                    .first_half
                    .subframes
                    .iter()
                    .chain(&r.second_half.subframes)
                {
                    let v = f64::from(s.right_grip);
                    sum_sq += v * v;
                }
            }
            (sum_sq / 64.0).sqrt()
        };
        let base = measure_rms(1.0);
        let boosted = measure_rms(1.45);
        assert!(
            boosted > base * 1.15,
            "expected rumble_scale=1.45 to boost strong recoil: base={base:.1}, boosted={boosted:.1}"
        );
    }
}
