//! Trigger synthesis transient quality benchmark for `sensed-proto`.

#![allow(clippy::all, clippy::pedantic)]

use sensed_proto::trigger_effects::{TriggerEffect, TriggerRenderer, TriggerTuning};

fn main() {
    println!("=== sensed-proto Trigger Renderer Benchmark ===");
    let tuning = TriggerTuning::default();

    // 1. Slow vs fast weapon pull crispness
    for (label, prev_pos, pull_pos) in [
        ("slow (Δzone=1)", 60_u8, 85_u8),
        ("fast (Δzone=5)", 30_u8, 180_u8),
    ] {
        let mut r = TriggerRenderer::default();
        let fx = TriggerEffect::Weapon {
            start_zone: 3,
            end_zone: 6,
            strength: 5,
        };
        let _ = r.render(fx, prev_pos, tuning);
        let (b1, burst1) = r.render(fx, pull_pos, tuning);
        let (b2, _) = r.render(fx, pull_pos, tuning);
        let mut all = Vec::new();
        all.extend_from_slice(&b1);
        all.extend_from_slice(&b2);
        let early_rms = (b1[..6].iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 6.0).sqrt();
        let late_rms = (b2[..6].iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / 6.0).sqrt();
        let peak = all.iter().map(|&x| x.unsigned_abs()).max().unwrap_or(0);
        println!(
            "[1] Weapon {label}: burst={burst1}, peak={peak}, early_rms={early_rms:.1}, late_rms={late_rms:.1}, ratio={:.2}",
            early_rms / late_rms.max(1e-6)
        );
    }

    // 2. Zone-exit click discontinuity for Vibration & Feedback
    for (name, fx) in [
        (
            "Vibration(80Hz,str=6)",
            TriggerEffect::Vibration {
                start_zone: 4,
                strength: 6,
                frequency_hz: 80,
            },
        ),
        (
            "DeepFeedback(str=6)",
            TriggerEffect::Feedback {
                start_zone: 7,
                strength: 6,
            },
        ),
    ] {
        let mut r = TriggerRenderer::default();
        let mut last = 0_i8;
        for _ in 0..5 {
            let (b, _) = r.render(fx, 210, tuning);
            last = b[15];
        }
        let (exit_b, _) = r.render(fx, 10, tuning);
        let step = (i32::from(exit_b[0]) - i32::from(last)).abs();
        println!(
            "[2] {name} zone-exit: last={last}, next={exit}, step={step}",
            exit = exit_b[0]
        );
    }

    // 3. Bow draw & snap-back
    let mut r = TriggerRenderer::default();
    let bow = TriggerEffect::Bow {
        start_zone: 2,
        end_zone: 7,
        strength: 5,
        snap_force: 7,
    };
    let (draw, _) = r.render(bow, 200, tuning);
    let (snap, burst) = r.render(bow, 100, tuning);
    println!(
        "[3] Bow draw_peak={}, snap_burst={burst}, snap_peak={}",
        draw.iter().map(|&x| x.unsigned_abs()).max().unwrap_or(0),
        snap.iter().map(|&x| x.unsigned_abs()).max().unwrap_or(0)
    );
}
