//! Two-stage anti-aliasing decimator (`48 kHz -> 8 kHz -> 2 kHz`).
//!
//! Stage 1 averages 6 samples (`48 kHz -> 8 kHz`, null at 8 kHz).
//! Stage 2 applies a 33-tap Blackman-windowed sinc FIR (`fc = 950 Hz`) and
//! decimates by 4 (`8 kHz -> 2 kHz`).

use sensed_core::HapticBlock2k;

/// 33-tap Blackman-windowed sinc low-pass taps at 8 kHz (`fc = 950 Hz`, unity DC gain).
const FIR_TAPS: [f32; 33] = [
    0.000_000_00,
    -0.000_073_19,
    -0.000_283_51,
    -0.000_231_76,
    0.000_799_96,
    0.003_028_96,
    0.005_059_41,
    0.003_679_19,
    -0.004_179_28,
    -0.017_596_28,
    -0.028_610_5,
    -0.023_590_41,
    0.009_627_03,
    0.072_168_32,
    0.148_866_53,
    0.212_618_43,
    0.237_434_2,
    0.212_618_43,
    0.148_866_53,
    0.072_168_32,
    0.009_627_03,
    -0.023_590_41,
    -0.028_610_5,
    -0.017_596_28,
    -0.004_179_28,
    0.003_679_19,
    0.005_059_41,
    0.003_028_96,
    0.000_799_96,
    -0.000_231_76,
    -0.000_283_51,
    -0.000_073_19,
    0.000_000_00,
];

/// Streaming stereo 48 kHz to 2 kHz decimator producing 8 ms (16-sample) blocks.
#[derive(Debug, Clone)]
pub struct Decimator2k {
    stage1_left: i32,
    stage1_right: i32,
    stage1_count: u8,
    stage2_count: u8,
    hist_left: [f32; 33],
    hist_right: [f32; 33],
    hist_idx: usize,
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
            hist_left: [0.0; 33],
            hist_right: [0.0; 33],
            hist_idx: 0,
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
        self.hist_left = [0.0; 33];
        self.hist_right = [0.0; 33];
        self.hist_idx = 0;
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

        self.out_left[self.out_len] = eval_fir(&self.hist_left, self.hist_idx);
        self.out_right[self.out_len] = eval_fir(&self.hist_right, self.hist_idx);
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

fn eval_fir(history: &[f32; 33], newest_idx: usize) -> i16 {
    let mut acc = 0.0_f32;
    let mut idx = newest_idx;
    for &tap in &FIR_TAPS {
        acc += history[idx] * tap;
        idx = if idx == 0 { history.len() - 1 } else { idx - 1 };
    }
    #[allow(clippy::cast_possible_truncation)]
    let rounded = f64::from(acc).round().clamp(-32768.0, 32767.0) as i16;
    rounded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn passes_750hz_and_rejects_2000hz_stopband() {
        let mut dec = Decimator2k::new();
        let mut blocks = Vec::new();
        for frame in 0..768 {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let s =
                (16000.0 * (2.0 * PI * 750.0 * f64::from(frame) / 48000.0).sin()).round() as i16;
            if let Some(b) = dec.push(s, -s) {
                blocks.push(b);
            }
        }
        assert_eq!(blocks.len(), 2);
        let max_l = blocks
            .iter()
            .flat_map(|b| b.left)
            .map(i16::abs)
            .max()
            .unwrap_or(0);
        assert!(max_l > 11000, "750 Hz passband too attenuated: {max_l}");

        dec.reset();
        let mut stop_blocks = Vec::new();
        for frame in 0..(768 * 2) {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let s =
                (16000.0 * (2.0 * PI * 2000.0 * f64::from(frame) / 48000.0).sin()).round() as i16;
            if let Some(b) = dec.push(s, s) {
                stop_blocks.push(b);
            }
        }
        assert_eq!(stop_blocks.len(), 4);
        let stop_max = stop_blocks[1..]
            .iter()
            .flat_map(|b| b.left)
            .map(i16::abs)
            .max()
            .unwrap_or(0);
        assert!(stop_max < 100, "2000 Hz stopband leaked: {stop_max}");
    }
}
