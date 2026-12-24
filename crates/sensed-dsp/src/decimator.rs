//! Two-stage anti-aliasing decimator (`48 kHz -> 8 kHz -> 2 kHz`) with DC/sub-bass HPF.
//!
//! - Stage 1 averages 6 samples (`48 kHz -> 8 kHz`, natural nulls at `8/16/24 kHz`).
//! - Stage 2 applies a 57-tap Kaiser-windowed sinc FIR (`fc = 850 Hz`, `beta = 5.6`)
//!   and decimates by 4 (`8 kHz -> 2 kHz`, `>32 dB` rejection at `1050 Hz`, `>70 dB` at `1200 Hz`).
//! - Stage 3 applies a 2nd-order `f64` Butterworth high-pass filter (`fc = 30 Hz`,
//!   `Q = 0.7071`) prior to `i16` quantization to eliminate DC drift and wasted sub-bass.

use sensed_core::HapticBlock2k;

/// 57-tap Kaiser-windowed sinc low-pass taps at 8 kHz (`fc = 850 Hz`, `beta = 5.6`, unity DC gain).
const FIR_TAPS: [f32; 57] = [
    -0.000_038_06,
    -0.000_302_11,
    -0.000_629_32,
    -0.000_758_07,
    -0.000_390_10,
    0.000_586_21,
    0.001_890_32,
    0.002_825_14,
    0.002_539_19,
    0.000_525_47,
    -0.002_874_39,
    -0.006_288_48,
    -0.007_702_35,
    -0.005_398_74,
    0.000_909_66,
    0.009_349_10,
    0.016_111_76,
    0.016_831_81,
    0.008_732_63,
    -0.007_343_69,
    -0.026_078_22,
    -0.038_704_18,
    -0.035_875_94,
    -0.011_452_52,
    0.034_309_49,
    0.093_619,
    0.152_820_67,
    0.196_497_62,
    0.212_576_21,
    0.196_497_62,
    0.152_820_67,
    0.093_619,
    0.034_309_49,
    -0.011_452_52,
    -0.035_875_94,
    -0.038_704_18,
    -0.026_078_22,
    -0.007_343_69,
    0.008_732_63,
    0.016_831_81,
    0.016_111_76,
    0.009_349_10,
    0.000_909_66,
    -0.005_398_74,
    -0.007_702_35,
    -0.006_288_48,
    -0.002_874_39,
    0.000_525_47,
    0.002_539_19,
    0.002_825_14,
    0.001_890_32,
    0.000_586_21,
    -0.000_390_10,
    -0.000_758_07,
    -0.000_629_32,
    -0.000_302_11,
    -0.000_038_06,
];

/// 2nd-order Butterworth HPF coefficients (`fc = 30 Hz`, `Q = 0.7071`, `fs = 2000 Hz`).
const HPF_B0: f64 = 0.935_526_706_991;
const HPF_B1: f64 = -1.871_053_413_983;
const HPF_B2: f64 = 0.935_526_706_991;
const HPF_A1: f64 = -1.866_892_279_712;
const HPF_A2: f64 = 0.875_214_548_254;

/// Direct Form II Transposed 2nd-order Butterworth high-pass filter.
#[derive(Debug, Clone, Copy, Default)]
struct BiquadHpf {
    z1: f64,
    z2: f64,
}

impl BiquadHpf {
    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn process(&mut self, x: f64) -> f64 {
        let input = if x.is_finite() { x } else { 0.0 };
        let y = HPF_B0 * input + self.z1;
        let next_z1 = HPF_B1 * input - HPF_A1 * y + self.z2;
        let next_z2 = HPF_B2 * input - HPF_A2 * y;
        // Flush subnormals to keep idle CPU fast.
        self.z1 = if next_z1.abs() < 1e-12 { 0.0 } else { next_z1 };
        self.z2 = if next_z2.abs() < 1e-12 { 0.0 } else { next_z2 };
        y
    }
}

/// Streaming stereo 48 kHz to 2 kHz decimator producing 8 ms (16-sample) blocks.
#[derive(Debug, Clone)]
pub struct Decimator2k {
    stage1_left: i32,
    stage1_right: i32,
    stage1_count: u8,
    stage2_count: u8,
    hist_left: [f32; 57],
    hist_right: [f32; 57],
    hist_idx: usize,
    hpf_left: BiquadHpf,
    hpf_right: BiquadHpf,
    out_left: [i16; 16],
    out_right: [i16; 16],
    out_len: usize,
    sequence: u32,
}

impl Default for Decimator2k {
    fn default() -> Self {
        Self::new()
    }
}

impl Decimator2k {
    /// Creates a zero-initialized decimator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stage1_left: 0,
            stage1_right: 0,
            stage1_count: 0,
            stage2_count: 0,
            hist_left: [0.0; 57],
            hist_right: [0.0; 57],
            hist_idx: 0,
            hpf_left: BiquadHpf { z1: 0.0, z2: 0.0 },
            hpf_right: BiquadHpf { z1: 0.0, z2: 0.0 },
            out_left: [0; 16],
            out_right: [0; 16],
            out_len: 0,
            sequence: 0,
        }
    }

    /// Resets filter history and partial accumulators while keeping sequence continuity optional.
    pub fn reset(&mut self) {
        self.stage1_left = 0;
        self.stage1_right = 0;
        self.stage1_count = 0;
        self.stage2_count = 0;
        self.hist_left = [0.0; 57];
        self.hist_right = [0.0; 57];
        self.hist_idx = 0;
        self.hpf_left.reset();
        self.hpf_right.reset();
        self.out_left = [0; 16];
        self.out_right = [0; 16];
        self.out_len = 0;
    }

    /// Feeds one 48 kHz stereo haptic frame, returning a completed block every 384 frames (8 ms).
    #[must_use]
    pub fn push(&mut self, left: i16, right: i16) -> Option<HapticBlock2k> {
        self.stage1_left += i32::from(left);
        self.stage1_right += i32::from(right);
        self.stage1_count += 1;
        if self.stage1_count < 6 {
            return None;
        }
        self.hist_idx = (self.hist_idx + 1) % FIR_TAPS.len();
        #[allow(clippy::cast_precision_loss)]
        {
            self.hist_left[self.hist_idx] = (self.stage1_left as f32) * (1.0 / 6.0);
            self.hist_right[self.hist_idx] = (self.stage1_right as f32) * (1.0 / 6.0);
        }
        self.stage1_left = 0;
        self.stage1_right = 0;
        self.stage1_count = 0;
        self.stage2_count += 1;
        if self.stage2_count < 4 {
            return None;
        }
        self.stage2_count = 0;

        let raw_l = f64::from(eval_fir_f32(&self.hist_left, self.hist_idx));
        let raw_r = f64::from(eval_fir_f32(&self.hist_right, self.hist_idx));
        #[allow(clippy::cast_possible_truncation)]
        {
            self.out_left[self.out_len] = self
                .hpf_left
                .process(raw_l)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            self.out_right[self.out_len] = self
                .hpf_right
                .process(raw_r)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
        }
        self.out_len += 1;
        if self.out_len < 16 {
            return None;
        }
        self.out_len = 0;
        self.sequence = self.sequence.wrapping_add(1);
        Some(HapticBlock2k {
            sequence: self.sequence,
            left: self.out_left,
            right: self.out_right,
        })
    }
}

fn eval_fir_f32(history: &[f32; 57], newest_idx: usize) -> f32 {
    let mut acc = 0.0_f32;
    let mut idx = newest_idx;
    for &tap in &FIR_TAPS {
        acc += history[idx] * tap;
        idx = if idx == 0 { history.len() - 1 } else { idx - 1 };
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn tone_peak(freq_hz: f64, amp: f64) -> i16 {
        let mut dec = Decimator2k::new();
        let mut blocks = Vec::new();
        for frame in 0..24_000 {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let s = (amp * (2.0 * PI * freq_hz * f64::from(frame) / 48_000.0).sin()).round() as i16;
            if let Some(b) = dec.push(s, -s) {
                blocks.push(b);
            }
        }
        blocks
            .iter()
            .skip(15)
            .flat_map(|b| b.left)
            .map(i16::abs)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn passes_750hz_and_rejects_2000hz_stopband() {
        let max_l = tone_peak(750.0, 16_000.0);
        assert!(max_l > 11_000, "750 Hz passband too attenuated: {max_l}");

        let stop_1050 = tone_peak(1050.0, 16_000.0);
        assert!(stop_1050 < 500, "1050 Hz stopband leaked: {stop_1050}");

        let stop_1200 = tone_peak(1200.0, 16_000.0);
        assert!(stop_1200 < 50, "1200 Hz stopband leaked: {stop_1200}");

        let stop_2000 = tone_peak(2000.0, 16_000.0);
        assert!(stop_2000 < 50, "2000 Hz stopband leaked: {stop_2000}");
    }

    #[test]
    fn rejects_dc_offset_and_attenuates_sub_bass() {
        // Pure DC offset must decay to ~0.
        let mut dc_dec = Decimator2k::new();
        let mut dc_blocks = Vec::new();
        for _ in 0..48_000 {
            if let Some(b) = dc_dec.push(8_000, -8_000) {
                dc_blocks.push(b);
            }
        }
        let dc_tail: Vec<f64> = dc_blocks
            .iter()
            .skip(60)
            .flat_map(|b| b.left.iter().map(|&x| f64::from(x)))
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let mean = dc_tail.iter().sum::<f64>() / dc_tail.len() as f64;
        assert!(mean.abs() < 1.0, "DC offset leaked: mean={mean}");

        // Combined DC + 15 Hz sub-bass must be strongly attenuated.
        let mut dec = Decimator2k::new();
        let mut blocks = Vec::new();
        for frame in 0..48_000 {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let sub = 10_000.0 * (2.0 * PI * 15.0 * f64::from(frame) / 48_000.0).sin();
            #[allow(clippy::cast_possible_truncation)]
            let s = (8_000.0 + sub).round().clamp(-32768.0, 32767.0) as i16;
            if let Some(b) = dec.push(s, s) {
                blocks.push(b);
            }
        }
        let tail: Vec<f64> = blocks
            .iter()
            .skip(60)
            .flat_map(|b| b.left.iter().map(|&x| f64::from(x)))
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let rms = (tail.iter().map(|x| x * x).sum::<f64>() / tail.len() as f64).sqrt();
        assert!(rms < 2_500.0, "15 Hz sub-bass not attenuated: rms={rms}");

        // Tactile 80 Hz body remains essentially untouched.
        let body = tone_peak(80.0, 16_000.0);
        assert!(body > 15_000, "80 Hz tactile band attenuated: {body}");
    }
}
