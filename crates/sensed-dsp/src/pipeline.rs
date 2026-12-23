//! Unified 2 kHz haptic mixing, AGC, thermal limiting, and underrun fade pipeline.

use crate::arbiter::{ArbiterInput, DualPolicy, TriggerArbiter};
use crate::limiter::{AgcConfig, RmsThermalLimiter, SlowMakeupAgc};
use crate::shaper::{ShaperConfig, ShaperSide, TransientShaper};
use sensed_core::{HapticBlock2k, MotorFrame, MotorSubframe};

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
    /// Peak thermal limiter gain reduction in dB (`<= 0.0`).
    pub limiter_gr_db: f64,
}

/// Stateful 8 ms haptic synthesis pipeline combining PCM, rumble, triggers, and protection stages.
#[derive(Debug, Clone, Default)]
pub struct HapticsPipeline {
    agc: SlowMakeupAgc,
    limiter: RmsThermalLimiter,
    arbiter: TriggerArbiter,
    left_shaper: TransientShaper,
    right_shaper: TransientShaper,
    last_left_pcm: [f64; 16],
    last_right_pcm: [f64; 16],
    underrun_fade_blocks: u8,
}

impl HapticsPipeline {
    /// Creates a new pipeline initialized at unity gain.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_pcm_block(
        &mut self,
        waveform: Option<&HapticBlock2k>,
        pcm_scale: f64,
    ) -> ([f64; 16], [f64; 16], bool) {
        let mut pcm_l = [0.0_f64; 16];
        let mut pcm_r = [0.0_f64; 16];
        let mut has_pcm = false;

        if let Some(block) = waveform {
            let scale = (127.0 / 32768.0) * pcm_scale.clamp(0.0, 3.0);
            for i in 0..16 {
                pcm_l[i] = f64::from(block.left[i]) * scale;
                pcm_r[i] = f64::from(block.right[i]) * scale;
                if block.left[i] != 0 || block.right[i] != 0 {
                    has_pcm = true;
                }
            }
            if has_pcm {
                self.last_left_pcm = pcm_l;
                self.last_right_pcm = pcm_r;
                self.underrun_fade_blocks = 2;
            } else {
                self.underrun_fade_blocks = 0;
            }
        } else if self.underrun_fade_blocks > 0 {
            let fade = if self.underrun_fade_blocks == 2 {
                0.5
            } else {
                0.25
            };
            self.underrun_fade_blocks -= 1;
            for i in 0..16 {
                pcm_l[i] = self.last_left_pcm[i] * fade;
                pcm_r[i] = self.last_right_pcm[i] * fade;
            }
            has_pcm = true;
        }

        (pcm_l, pcm_r, has_pcm)
    }

    fn build_half_frame(
        trig: [i8; 16],
        clamped_l: &[i8],
        clamped_r: &[i8],
        start: usize,
        route: sensed_core::TriggerRoute,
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
    #[allow(clippy::too_many_arguments)]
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
        let (pcm_l, pcm_r, has_pcm) = self.resolve_pcm_block(waveform, cfg.pcm_scale);
        let agc_gain = if waveform.is_some() {
            self.agc.update(&pcm_l, &pcm_r, cfg.agc)
        } else {
            self.agc.gain()
        };

        let r_scale = cfg.rumble_scale.clamp(0.0, 3.0);
        let tex_l = self.left_shaper.render_block(
            (f64::from(rumble_low) / 255.0) * r_scale,
            cfg.shaper,
            LEFT_GRIP_SHAPER,
        );
        let tex_r = self.right_shaper.render_block(
            (f64::from(rumble_high) / 255.0) * r_scale,
            cfg.shaper,
            RIGHT_GRIP_SHAPER,
        );

        let mut grip_l = [0.0_f64; 16];
        let mut grip_r = [0.0_f64; 16];
        for i in 0..16 {
            let add_tex = cfg.mix_rumble_with_pcm || !has_pcm;
            grip_l[i] = pcm_l[i] * agc_gain + if add_tex { tex_l[i] } else { 0.0 };
            grip_r[i] = pcm_r[i] * agc_gain + if add_tex { tex_r[i] } else { 0.0 };
        }

        let left_active = left_trigger.iter().any(|&s| s != 0);
        let right_active = right_trigger.iter().any(|&s| s != 0);
        let duck = if left_active || right_active {
            cfg.grip_trigger_duck
        } else {
            1.0
        };
        let (clamped_l, clamped_r, gr_db) = self.limiter.apply(
            &mut grip_l,
            &mut grip_r,
            cfg.agc.rms_target,
            duck,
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
        let mut trig = [0_i8; 16];
        for (i, slot) in trig.iter_mut().enumerate() {
            let mixed = f32::from(left_trigger[i]) * decision.left_weight
                + f32::from(right_trigger[i]) * decision.right_weight;
            #[allow(clippy::cast_possible_truncation)]
            {
                *slot = mixed.round().clamp(-127.0, 127.0) as i8;
            }
        }
        let enable_trigger = left_active || right_active;
        let enable_grips = clamped_l.iter().any(|&s| s != 0) || clamped_r.iter().any(|&s| s != 0);

        TickResult {
            first_half: Self::build_half_frame(
                trig,
                &clamped_l,
                &clamped_r,
                0,
                decision.route,
                enable_trigger,
                enable_grips,
            ),
            second_half: Self::build_half_frame(
                trig,
                &clamped_l,
                &clamped_r,
                8,
                decision.route,
                enable_trigger,
                enable_grips,
            ),
            auto_pcm_gain: agc_gain,
            limiter_gr_db: gr_db,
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
        let p1 = t1.first_half.subframes[0].left_grip;
        let t2 = pipe.render_pair(&cfg, None, 0, 0, [0; 16], [0; 16], false, false);
        let p2 = t2.first_half.subframes[0].left_grip;
        assert!(p2 > 0 && p2 < p1, "expected smooth fade: p1={p1}, p2={p2}");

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
}
