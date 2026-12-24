//! Quantitative DSP benchmark suite for evaluating `sensed-dsp` revisions.

#![allow(clippy::all, clippy::pedantic)]

use sensed_core::HapticBlock2k;
use sensed_dsp::arbiter::{ArbiterInput, DualPolicy, TriggerArbiter};
use sensed_dsp::decimator::Decimator2k;
use sensed_dsp::pipeline::{HapticsPipeline, PipelineConfig};
use sensed_dsp::shaper::{ShaperConfig, ShaperSide, TransientShaper};
use std::f64::consts::PI;
use std::time::Instant;

fn sine_block(freq_hz: f64, amp: f64, start_sample: usize, seq: u32) -> HapticBlock2k {
    let mut left = [0_i16; 16];
    let mut right = [0_i16; 16];
    for i in 0..16 {
        let t = (start_sample + i) as f64 / 2000.0;
        let v = (amp * (2.0 * PI * freq_hz * t).sin())
            .round()
            .clamp(-32768.0, 32767.0) as i16;
        left[i] = v;
        right[i] = v;
    }
    HapticBlock2k {
        sequence: seq,
        left,
        right,
    }
}

fn measure_tone_gain_db(freq_hz: f64) -> f64 {
    let mut dec = Decimator2k::new();
    let amp = 16000.0;
    let mut blocks = Vec::new();
    for frame in 0..(48_000 / 2) {
        let s = (amp * (2.0 * PI * freq_hz * (frame as f64) / 48_000.0).sin())
            .round()
            .clamp(-32768.0, 32767.0) as i16;
        if let Some(b) = dec.push(s, s) {
            blocks.push(b);
        }
    }
    // Skip first 100 ms transient.
    let mut max_out = 0.0_f64;
    for b in blocks.iter().skip(13) {
        for &s in &b.left {
            max_out = max_out.max(f64::from(s).abs());
        }
    }
    20.0 * (max_out.max(1e-6) / amp).log10()
}

fn extract_grip_pair(res: &sensed_dsp::pipeline::TickResult) -> ([i8; 16], [i8; 16]) {
    let mut l = [0_i8; 16];
    let mut r = [0_i8; 16];
    for i in 0..8 {
        l[i] = res.first_half.subframes[i].left_grip;
        r[i] = res.first_half.subframes[i].right_grip;
        l[i + 8] = res.second_half.subframes[i].left_grip;
        r[i + 8] = res.second_half.subframes[i].right_grip;
    }
    (l, r)
}

fn extract_trig(res: &sensed_dsp::pipeline::TickResult) -> [i8; 16] {
    let mut t = [0_i8; 16];
    for i in 0..8 {
        t[i] = res.first_half.subframes[i].trigger;
        t[i + 8] = res.second_half.subframes[i].trigger;
    }
    t
}

fn main() {
    println!("=== sensed-dsp Benchmark ===");

    // 1. DC Offset + 15 Hz Sub-Bass rejection
    let mut dec = Decimator2k::new();
    let mut dc_blocks = Vec::new();
    for frame in 0..48_000 {
        let sub = 10_000.0 * (2.0 * PI * 15.0 * (frame as f64) / 48_000.0).sin();
        let s = (8000.0 + sub).round().clamp(-32768.0, 32767.0) as i16;
        if let Some(b) = dec.push(s, s) {
            dc_blocks.push(b);
        }
    }
    let dc_tail: Vec<f64> = dc_blocks
        .iter()
        .skip(60)
        .flat_map(|b| b.left.iter().map(|&x| f64::from(x)))
        .collect();
    let dc_rms = (dc_tail.iter().map(|x| x * x).sum::<f64>() / dc_tail.len() as f64).sqrt();
    let dc_mean = dc_tail.iter().sum::<f64>() / dc_tail.len() as f64;
    println!("[1] DC(8000)+15Hz(10000): tail_mean={dc_mean:.1}, tail_rms={dc_rms:.1}");

    // 2. Frequency response & stopband aliasing
    println!("[2] Decimator2k frequency response (dB):");
    for f in [
        10.0, 20.0, 30.0, 50.0, 100.0, 200.0, 400.0, 700.0, 800.0, 900.0, 950.0, 1050.0, 1200.0,
        1500.0, 2000.0, 4000.0,
    ] {
        println!("    {f:>6.0} Hz: {:>7.2} dB", measure_tone_gain_db(f));
    }

    // 3. Underrun continuity (100 Hz PCM -> 3 missing blocks -> resume)
    let mut pipe = HapticsPipeline::new();
    let cfg = PipelineConfig {
        agc: sensed_dsp::limiter::AgcConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut prev = 0_i8;
    let mut max_step_underrun = 0_i32;
    let mut seq = 0_u32;
    for tick in 0..40 {
        let block = if (20..23).contains(&tick) {
            None
        } else {
            seq += 1;
            Some(sine_block(100.0, 18_000.0, tick * 16, seq))
        };
        let res = pipe.render_pair(&cfg, block.as_ref(), 0, 0, [0; 16], [0; 16], false, false);
        let (l, _) = extract_grip_pair(&res);
        if tick >= 19 && tick <= 24 {
            for &s in &l {
                let d = (i32::from(s) - i32::from(prev)).abs();
                if tick >= 20 {
                    max_step_underrun = max_step_underrun.max(d);
                }
                prev = s;
            }
        } else {
            prev = l[15];
        }
    }
    println!("[3] Underrun(100Hz, 3 missed): max_sample_step={max_step_underrun}");

    // 4. Trigger duck step discontinuity
    let mut pipe = HapticsPipeline::new();
    let duck_cfg = PipelineConfig {
        grip_trigger_duck: 0.45,
        agc: sensed_dsp::limiter::AgcConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut prev = 0_i8;
    let mut max_step_duck = 0_i32;
    for tick in 0..30 {
        let block = sine_block(80.0, 20_000.0, tick * 16, tick as u32);
        let trig = if (10..20).contains(&tick) {
            [40_i8; 16]
        } else {
            [0_i8; 16]
        };
        let res = pipe.render_pair(&duck_cfg, Some(&block), 0, 0, trig, [0; 16], false, false);
        let (l, _) = extract_grip_pair(&res);
        if tick == 10 || tick == 20 {
            let boundary_step = (i32::from(l[0]) - i32::from(prev)).abs();
            max_step_duck = max_step_duck.max(boundary_step);
        }
        prev = l[15];
    }
    println!("[4] Duck(0.45) toggle boundary: max_boundary_step={max_step_duck}");

    // 5. AGC anti-pumping (10 s quiet ambient rms~6 -> sudden gunshot)
    let mut pipe = HapticsPipeline::new();
    let agc_cfg = PipelineConfig::default();
    let mut max_ambient_gain = 1.0_f64;
    for tick in 0..1250 {
        // 10 s @ 8 ms/tick, quiet ~1900 i16 (~7.4 pre-gain rms)
        let block = sine_block(70.0, 2000.0, tick * 16, tick as u32);
        let res = pipe.render_pair(&agc_cfg, Some(&block), 0, 0, [0; 16], [0; 16], false, false);
        max_ambient_gain = max_ambient_gain.max(res.auto_pcm_gain);
    }
    let shot = sine_block(90.0, 28_000.0, 1250 * 16, 1250);
    let shot_res = pipe.render_pair(&agc_cfg, Some(&shot), 0, 0, [0; 16], [0; 16], false, false);
    println!(
        "[5] AGC pumping(10s ambient -> shot): max_ambient_gain={max_ambient_gain:.2}x, shot_gr_db={:.2}",
        shot_res.limiter_gr_db
    );

    // 6. Thermal limiter stereo balance (asymmetric + symmetric)
    let mut pipe = HapticsPipeline::new();
    let lim_cfg = PipelineConfig {
        agc: sensed_dsp::limiter::AgcConfig {
            enabled: false,
            rms_target: 65.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut center_imbal = 0.0_f64;
    for tick in 0..30 {
        let block = sine_block(80.0, 30_000.0, tick * 16, tick as u32);
        let res = pipe.render_pair(&lim_cfg, Some(&block), 0, 0, [0; 16], [0; 16], false, false);
        let (l, r) = extract_grip_pair(&res);
        let l_rms = (l.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 16.0).sqrt();
        let r_rms = (r.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 16.0).sqrt();
        center_imbal = center_imbal.max((l_rms - r_rms).abs());
    }
    let mut pipe_pan = HapticsPipeline::new();
    let mut pan_l_rms = 0.0_f64;
    let mut pan_r_rms = 0.0_f64;
    for tick in 0..30 {
        let mut block = sine_block(80.0, 30_000.0, tick * 16, tick as u32);
        for s in &mut block.right {
            *s = (*s) / 4;
        }
        let res =
            pipe_pan.render_pair(&lim_cfg, Some(&block), 0, 0, [0; 16], [0; 16], false, false);
        let (l, r) = extract_grip_pair(&res);
        pan_l_rms = (l.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 16.0).sqrt();
        pan_r_rms = (r.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 16.0).sqrt();
    }
    println!(
        "[6] Limiter balance: center_imbal={center_imbal:.2}, panned_4:1_ratio={:.2}x",
        pan_l_rms / pan_r_rms.max(1e-6)
    );

    // 7. TransientShaper hold & boundary smoothness
    let mut sh = TransientShaper::default();
    let scfg = ShaperConfig::default();
    let side = ShaperSide {
        attack_ms: 3.0,
        release_ms: 10.0,
        primary_hz: 60.0,
        primary_weight: 0.6,
        harmonic_hz: 90.0,
        harmonic_weight: 0.4,
    };
    let mut prev_peak = 0.0_f64;
    let mut max_drop = 0.0_f64;
    for tick in 0..20 {
        let u = if tick < 3 { 0.85 } else { 0.0 };
        let b = sh.render_block(u, scfg, side);
        let peak = b.iter().map(|x| x.abs()).fold(0.0_f64, f64::max);
        if tick >= 3 {
            max_drop = max_drop.max((prev_peak - peak).abs());
        }
        prev_peak = peak;
    }
    println!("[7] Shaper(0.85->0.0, hold=80ms): max_block_peak_drop={max_drop:.2}");

    // 8. Dual-trigger overlap clipping & Priority switch discontinuity
    let mut pipe = HapticsPipeline::new();
    let mix_cfg = PipelineConfig {
        dual_policy: DualPolicy::WeightedMix,
        ..Default::default()
    };
    let lt = [110_i8; 16];
    let rt = [105_i8; 16];
    let res = pipe.render_pair(&mix_cfg, None, 0, 0, lt, rt, true, false);
    let tr = extract_trig(&res);
    let clipped = tr.iter().filter(|&&s| s.unsigned_abs() >= 127).count();

    let mut pri_pipe = HapticsPipeline::new();
    let pri_cfg = PipelineConfig {
        dual_policy: DualPolicy::Priority,
        ..Default::default()
    };
    let _ = pri_pipe.render_pair(&pri_cfg, None, 0, 0, [90_i8; 16], [-90_i8; 16], true, false);
    let r2 = pri_pipe.render_pair(&pri_cfg, None, 0, 0, [90_i8; 16], [-90_i8; 16], false, true);
    let tr2 = extract_trig(&r2);
    let switch_step = (i32::from(tr2[0]) - 90).abs();
    println!(
        "[8] Dual-trigger: weighted_mix_clipped={clipped}/16, priority_switch_step={switch_step}"
    );

    // 9. TriggerArbiter sanity check
    let mut arb = TriggerArbiter::default();
    let d = arb.decide(
        DualPolicy::WeightedMix,
        ArbiterInput {
            left_active: true,
            right_active: true,
            identical: false,
            left_burst: true,
            right_burst: true,
        },
    );
    println!(
        "[9] Arbiter WeightedMix both_burst weights: L={:.2}, R={:.2} (sum={:.2})",
        d.left_weight,
        d.right_weight,
        d.left_weight + d.right_weight
    );

    // 10. Throughput benchmark (100,000 ticks = 13.3 min)
    let mut pipe = HapticsPipeline::new();
    let pcfg = PipelineConfig::default();
    let b = sine_block(90.0, 18_000.0, 0, 1);
    let start = Instant::now();
    let mut acc = 0_i64;
    for i in 0..100_000_u32 {
        let res = pipe.render_pair(
            &pcfg,
            Some(&b),
            120,
            80,
            [30; 16],
            [-20; 16],
            i % 10 == 0,
            false,
        );
        acc += i64::from(res.first_half.subframes[0].left_grip);
    }
    let elapsed = start.elapsed();
    let us_per_tick = elapsed.as_secs_f64() * 1e6 / 100_000.0;
    println!(
        "[10] Throughput: 100k ticks in {:.2} ms ({us_per_tick:.2} us/tick, sink={acc})",
        elapsed.as_secs_f64() * 1e3
    );
}
