//! Multi-resolution procedural ARGB32 SDF tray icons for `sensed`.
//!
//! Renders crisp anti-aliased icons at `(22, 32, 48, 64)` in network byte order
//! (`[A, R, G, B]`) with outer halo, high-contrast ring (Breeze Dark & Light),
//! and colorblind-safe 4-corner geometric badges.

/// Icon sizes emitted in `org.kde.StatusNotifierItem::IconPixmap`.
#[cfg(any(unix, test))]
pub const ICON_SIZES: [i32; 4] = [22, 32, 48, 64];

/// Primary status driving base circle color and bottom-right badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryState {
    /// Connected over USB cable.
    RunningWired,
    /// Connected over 2.4 GHz wireless dongle (`battery_pct` drives arc at >=32px).
    RunningWireless {
        /// Battery percentage (`0..=100`).
        battery_pct: Option<u8>,
    },
    /// Charging or full on battery charger.
    Charging {
        /// `true` when battery reports full rather than actively charging.
        full: bool,
    },
    /// Battery at or below 15% while discharging.
    LowBattery,
    /// Daemon alive, waiting for controller to connect or wake.
    Waiting,
    /// Controller running, but virtual audio sink or capture stream is down.
    Degraded,
    /// Waiting, and an unsupported Gamepad/Joystick HID device is attached.
    UnsupportedDetected,
    /// `sensed.service` is stopped / unreachable.
    Stopped,
}

/// Optional top-left badge reflecting active profile source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileBadge {
    /// Default built-in profile.
    None,
    /// Auto-detected or wrapper-pinned game profile.
    AutoGame,
    /// Manually overridden profile.
    Manual,
}

/// Complete visual state rendered into the tray icon pixmap set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconVisualState {
    /// Primary connection/health state.
    pub primary: PrimaryState,
    /// Top-left profile indicator badge.
    pub profile_badge: ProfileBadge,
    /// Bottom-left indicator when RGB is `paused_at_limit` or `degraded`.
    pub rgb_issue: bool,
}

impl Default for IconVisualState {
    fn default() -> Self {
        Self {
            primary: PrimaryState::Stopped,
            profile_badge: ProfileBadge::None,
            rgb_issue: false,
        }
    }
}

impl IconVisualState {
    /// Returns `true` if SNI `Status` should be `"NeedsAttention"`.
    #[cfg(any(unix, test))]
    #[must_use]
    pub const fn needs_attention(self) -> bool {
        matches!(
            self.primary,
            PrimaryState::Degraded | PrimaryState::LowBattery | PrimaryState::UnsupportedDetected
        )
    }
}

/// Generates all 4 standard `HiDPI` ARGB32 pixmaps (`22, 32, 48, 64`).
#[cfg(any(unix, test))]
#[must_use]
pub fn render_icon_pixmap_set(visual: IconVisualState) -> Vec<(i32, i32, Vec<u8>)> {
    ICON_SIZES
        .iter()
        .map(|&s| (s, s, render_icon_size(visual, s)))
        .collect()
}

/// Renders one square ARGB32 pixmap of side length `size_px`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_icon_size(visual: IconVisualState, size_px: i32) -> Vec<u8> {
    let (bg, bg_bot, ring, glyph_dim) = match visual.primary {
        PrimaryState::RunningWired
        | PrimaryState::RunningWireless { .. }
        | PrimaryState::Charging { .. } => (
            (52.0_f32, 212.0, 108.0),
            (26.0, 168.0, 76.0),
            (18.0, 128.0, 58.0),
            1.0_f32,
        ),
        PrimaryState::LowBattery => (
            (255.0, 170.0, 58.0),
            (226.0, 120.0, 32.0),
            (166.0, 76.0, 16.0),
            1.0,
        ),
        PrimaryState::Waiting => (
            (168.0, 174.0, 186.0),
            (126.0, 134.0, 148.0),
            (88.0, 96.0, 108.0),
            0.82,
        ),
        PrimaryState::Degraded => (
            (255.0, 102.0, 82.0),
            (224.0, 62.0, 48.0),
            (158.0, 36.0, 28.0),
            1.0,
        ),
        PrimaryState::UnsupportedDetected => (
            (255.0, 184.0, 68.0),
            (228.0, 138.0, 34.0),
            (164.0, 92.0, 18.0),
            0.86,
        ),
        PrimaryState::Stopped => (
            (128.0, 132.0, 142.0),
            (94.0, 98.0, 108.0),
            (64.0, 68.0, 78.0),
            0.64,
        ),
    };

    let size = usize::try_from(size_px.max(16)).unwrap_or(32);
    #[allow(clippy::cast_precision_loss)]
    let size_f = size as f32;
    let mut out = vec![0_u8; size * size * 4];
    let aa = 2.0 / size_f;
    let small = size <= 24;

    for y in 0..size {
        for x in 0..size {
            #[allow(clippy::cast_precision_loss)]
            let nx = ((x as f32 + 0.5) / size_f) * 2.0 - 1.0;
            #[allow(clippy::cast_precision_loss)]
            let ny = ((y as f32 + 0.5) / size_f) * 2.0 - 1.0;
            let dist = (nx * nx + ny * ny).sqrt();

            // Outer halo (1px subtle dark contrast ring for Breeze Light/Dark panels).
            let halo_a = ((0.94 + aa - dist) / aa).clamp(0.0, 1.0) * 0.22;
            let disc_a = ((0.86 + aa * 0.7 - dist) / aa).clamp(0.0, 1.0);
            let mut a = halo_a.max(disc_a);
            let grad_t = ((ny + 0.86) / 1.72).clamp(0.0, 1.0);
            let disc_r = bg.0 + (bg_bot.0 - bg.0) * grad_t;
            let disc_g = bg.1 + (bg_bot.1 - bg.1) * grad_t;
            let disc_b = bg.2 + (bg_bot.2 - bg.2) * grad_t;
            let (mut r, mut g, mut b) = if disc_a > 0.01 {
                if dist >= 0.73 {
                    ring
                } else {
                    (disc_r, disc_g, disc_b)
                }
            } else {
                (20.0, 24.0, 28.0)
            };

            if disc_a > 0.01 {
                // Sleek 270-degree Apple-style battery gauge arc on rim at >= 32 px.
                if !small
                    && let PrimaryState::RunningWireless {
                        battery_pct: Some(pct),
                    } = visual.primary
                    && (0.73..=0.84).contains(&dist)
                {
                    // Rotate so 0% starts at top (-pi/2) and sweeps clockwise up to 270 deg.
                    let raw = ny.atan2(nx) + std::f32::consts::FRAC_PI_2;
                    let cw = if raw < 0.0 {
                        raw + std::f32::consts::TAU
                    } else {
                        raw
                    };
                    let max_sweep = 1.5 * std::f32::consts::PI;
                    if cw <= max_sweep {
                        let fill = max_sweep * (f32::from(pct.min(100)) / 100.0);
                        if cw <= fill {
                            blend(&mut r, &mut g, &mut b, (248.0, 252.0, 250.0), 0.96);
                        } else {
                            blend(&mut r, &mut g, &mut b, (255.0, 255.0, 255.0), 0.22);
                        }
                    }
                }

                // Minimal gamepad glyph.
                let body = rounded_box_sdf(nx, ny - 0.02, 0.39, 0.22, 0.17);
                let lg = ((nx + 0.30).powi(2) + (ny - 0.23).powi(2)).sqrt() - 0.145;
                let rg = ((nx - 0.30).powi(2) + (ny - 0.23).powi(2)).sqrt() - 0.145;
                let glyph_a = ((0.03 - body.min(lg).min(rg)) / aa).clamp(0.0, 1.0) * glyph_dim;
                blend(&mut r, &mut g, &mut b, (252.0, 253.0, 255.0), glyph_a);

                let dpad = ((nx + 0.20).powi(2) + ny.powi(2)).sqrt() - 0.085;
                let btn = ((nx - 0.20).powi(2) + ny.powi(2)).sqrt() - 0.08;
                let cut_a = ((0.02 - dpad.min(btn)) / aa).clamp(0.0, 1.0);
                blend(&mut r, &mut g, &mut b, (disc_r, disc_g, disc_b), cut_a);

                // Diagonal slash for Stopped state.
                if matches!(visual.primary, PrimaryState::Stopped) {
                    let slash = ((nx + ny).abs() / std::f32::consts::SQRT_2) - 0.055;
                    let sa =
                        ((0.02 - slash) / aa).clamp(0.0, 1.0) * f32::from(u8::from(dist < 0.72));
                    blend(&mut r, &mut g, &mut b, (235.0, 240.0, 245.0), sa * 0.9);
                }
            }

            // Corner 1: Top-left profile badge (AutoGame = blue, Manual = purple).
            match visual.profile_badge {
                ProfileBadge::AutoGame => {
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (-0.62, -0.62),
                        0.23,
                        aa,
                        (56.0, 152.0, 255.0),
                    );
                }
                ProfileBadge::Manual => {
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (-0.62, -0.62),
                        0.23,
                        aa,
                        (156.0, 104.0, 244.0),
                    );
                }
                ProfileBadge::None => {}
            }

            // Corner 2: Top-right LowBattery red dot badge.
            if matches!(visual.primary, PrimaryState::LowBattery) {
                draw_dot(
                    &mut a,
                    &mut r,
                    &mut g,
                    &mut b,
                    nx,
                    ny,
                    (0.62, -0.62),
                    0.26,
                    aa,
                    (232.0, 58.0, 58.0),
                );
            }

            // Corner 3: Bottom-left RGB paused/degraded circle (skipped at 22px for crispness).
            if visual.rgb_issue && !small {
                draw_dot(
                    &mut a,
                    &mut r,
                    &mut g,
                    &mut b,
                    nx,
                    ny,
                    (-0.62, 0.62),
                    0.23,
                    aa,
                    (168.0, 128.0, 224.0),
                );
                let sl = ((nx + 0.62) + (ny - 0.62)).abs() / std::f32::consts::SQRT_2 - 0.04;
                let inside = ((nx + 0.62).powi(2) + (ny - 0.62).powi(2)).sqrt() < 0.17;
                if inside {
                    let sa = ((0.015 - sl) / aa).clamp(0.0, 1.0);
                    blend(&mut r, &mut g, &mut b, (255.0, 255.0, 255.0), sa);
                }
            }

            // Corner 4: Bottom-right primary connection / alert badge.
            match visual.primary {
                PrimaryState::RunningWired => {
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (0.62, 0.62),
                        0.26,
                        aa,
                        (56.0, 152.0, 255.0),
                    );
                }
                PrimaryState::Charging { full } => {
                    let color = if full {
                        (96.0, 232.0, 128.0)
                    } else {
                        (255.0, 214.0, 64.0)
                    };
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (0.62, 0.62),
                        0.26,
                        aa,
                        color,
                    );
                }
                PrimaryState::Degraded => {
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (0.62, 0.62),
                        0.28,
                        aa,
                        (245.0, 210.0, 48.0),
                    );
                    let bar = rounded_box_sdf(nx - 0.62, ny - 0.56, 0.045, 0.10, 0.02);
                    let dot = ((nx - 0.62).powi(2) + (ny - 0.74).powi(2)).sqrt() - 0.045;
                    let ea = ((0.02 - bar.min(dot)) / aa).clamp(0.0, 1.0);
                    blend(&mut r, &mut g, &mut b, (32.0, 20.0, 12.0), ea);
                }
                PrimaryState::UnsupportedDetected => {
                    draw_dot(
                        &mut a,
                        &mut r,
                        &mut g,
                        &mut b,
                        nx,
                        ny,
                        (0.62, 0.62),
                        0.28,
                        aa,
                        (56.0, 130.0, 224.0),
                    );
                    let dot = ((nx - 0.62).powi(2) + (ny - 0.74).powi(2)).sqrt() - 0.045;
                    let qtop = ((nx - 0.62).powi(2) + (ny - 0.56).powi(2)).sqrt() - 0.075;
                    let qa = ((0.02 - dot.min(qtop)) / aa).clamp(0.0, 1.0);
                    blend(&mut r, &mut g, &mut b, (255.0, 255.0, 255.0), qa);
                }
                _ => {}
            }

            let idx = (y * size + x) * 4;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                out[idx] = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 1] = r.round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = g.round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = b.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments, clippy::many_single_char_names)]
fn draw_dot(
    a: &mut f32,
    r: &mut f32,
    g: &mut f32,
    b: &mut f32,
    nx: f32,
    ny: f32,
    center: (f32, f32),
    radius: f32,
    aa: f32,
    color: (f32, f32, f32),
) {
    let d = ((nx - center.0).powi(2) + (ny - center.1).powi(2)).sqrt();
    let border_a = ((radius + 0.06 + aa - d) / aa).clamp(0.0, 1.0);
    if border_a > 0.01 {
        *a = a.max(border_a);
        blend(r, g, b, (250.0, 252.0, 255.0), border_a);
    }
    let fill_a = ((radius + aa - d) / aa).clamp(0.0, 1.0);
    if fill_a > 0.01 {
        blend(r, g, b, color, fill_a);
    }
}

fn blend(r: &mut f32, g: &mut f32, b: &mut f32, target: (f32, f32, f32), alpha: f32) {
    *r = *r * (1.0 - alpha) + target.0 * alpha;
    *g = *g * (1.0 - alpha) + target.1 * alpha;
    *b = *b * (1.0 - alpha) + target.2 * alpha;
}

fn rounded_box_sdf(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_w - radius);
    let qy = py.abs() - (half_h - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmap_set_outputs_four_hidpi_sizes_and_distinct_states() {
        let base = IconVisualState {
            primary: PrimaryState::RunningWireless {
                battery_pct: Some(85),
            },
            profile_badge: ProfileBadge::None,
            rgb_issue: false,
        };
        let set = render_icon_pixmap_set(base);
        assert_eq!(set.len(), 4);
        for (idx, &expected_px) in ICON_SIZES.iter().enumerate() {
            let (w, h, ref bytes) = set[idx];
            assert_eq!(w, expected_px);
            assert_eq!(h, expected_px);
            assert_eq!(
                bytes.len(),
                usize::try_from(expected_px * expected_px * 4).expect("len")
            );
        }

        let degraded = IconVisualState {
            primary: PrimaryState::Degraded,
            ..base
        };
        let wired = IconVisualState {
            primary: PrimaryState::RunningWired,
            ..base
        };
        let rgb = IconVisualState {
            rgb_issue: true,
            ..base
        };
        let manual = IconVisualState {
            profile_badge: ProfileBadge::Manual,
            ..base
        };
        let low = IconVisualState {
            primary: PrimaryState::LowBattery,
            ..base
        };
        let unsup = IconVisualState {
            primary: PrimaryState::UnsupportedDetected,
            ..base
        };
        assert!(degraded.needs_attention());
        assert!(low.needs_attention());
        assert!(unsup.needs_attention());
        assert!(!base.needs_attention());

        let b32 = render_icon_size(base, 32);
        assert_ne!(b32, render_icon_size(degraded, 32));
        assert_ne!(b32, render_icon_size(wired, 32));
        assert_ne!(b32, render_icon_size(rgb, 32));
        assert_ne!(b32, render_icon_size(manual, 32));
        assert_ne!(b32, render_icon_size(low, 32));
        assert_ne!(b32, render_icon_size(unsup, 32));
        assert_ne!(b32, render_icon_size(IconVisualState::default(), 32));
    }
}
