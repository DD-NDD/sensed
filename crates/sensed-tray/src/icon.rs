//! Apple/SF-Symbols-inspired borderless monochrome SDF tray icons for `sensed`.
//!
//! Renders 2×-supersampled anti-aliased straight ARGB32 icons (`[A, R, G, B]`)
//! with:
//! - Crisp gamepad silhouette (D-pad cross + 2 diagonal SF-style face dots)
//! - Integrated micro battery capsule bar beneath the grips (readable at 16–22px)
//! - At most ONE exception badge (`!` red / `?` amber) with transparent knockout
//! - Zeroed RGB wherever `alpha == 0` to eliminate edge fringing on light panels.

/// Icon sizes emitted in `org.kde.StatusNotifierItem::IconPixmap`.
#[cfg(any(unix, test))]
pub const ICON_SIZES: [i32; 4] = [22, 32, 48, 64];

/// Primary visual state mapped directly to one distinct monochrome geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryState {
    /// Connected over USB cable (solid glyph, no battery bar).
    RunningWired,
    /// Connected over 2.4 GHz wireless dongle (solid glyph + battery bar).
    RunningWireless {
        /// Battery percentage (`0..=100`).
        battery_pct: Option<u8>,
    },
    /// Actively charging or fully charged (solid glyph + green battery bar).
    Charging {
        /// Battery percentage (`0..=100`), if reported.
        battery_pct: Option<u8>,
        /// `true` when battery reports full rather than actively charging.
        full: bool,
    },
    /// Battery low (`<= 20%` amber, `<= 10%` red critical).
    LowBattery {
        /// Battery percentage (`0..=20`).
        battery_pct: u8,
        /// `true` at `<= 10%`.
        critical: bool,
    },
    /// Daemon alive, waiting for controller to connect or wake (hollow outline).
    Waiting,
    /// Controller running, but virtual audio sink or capture is offline (`!` badge).
    Degraded,
    /// Waiting, and an unsupported gamepad/joystick HID device is attached (`?` badge).
    UnsupportedDetected,
    /// Daemon stopped / unreachable (muted glyph + diagonal slash).
    Stopped,
}

/// Complete visual state rendered into the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconVisualState {
    /// Primary connection/battery/alert state.
    pub primary: PrimaryState,
}

impl Default for IconVisualState {
    fn default() -> Self {
        Self {
            primary: PrimaryState::Stopped,
        }
    }
}

impl IconVisualState {
    /// Returns `true` when SNI `Status` should be `"NeedsAttention"`.
    #[cfg(any(unix, test))]
    #[must_use]
    pub const fn needs_attention(self) -> bool {
        matches!(
            self.primary,
            PrimaryState::Degraded | PrimaryState::LowBattery { critical: true, .. }
        )
    }

    /// Returns a coarse key for change detection that ignores harmless 1% battery drops
    /// when deciding whether to emit attention signals.
    #[cfg(any(unix, test))]
    #[must_use]
    pub const fn attention_key(self) -> u8 {
        match self.primary {
            PrimaryState::Degraded => 2,
            PrimaryState::LowBattery { critical: true, .. } => 1,
            _ => 0,
        }
    }
}

/// Palette adapted for either a dark or light taskbar/panel background.
#[derive(Debug, Clone, Copy)]
struct Palette {
    fg: [f32; 4],
    fg_wait: [f32; 4],
    fg_off: [f32; 4],
    fg_slash: [f32; 4],
    fg_track: [f32; 4],
    charging: [f32; 4],
    warning: [f32; 4],
    critical: [f32; 4],
    on_warning: [f32; 4],
    on_critical: [f32; 4],
}

const DARK_PANEL: Palette = Palette {
    fg: [245.0, 245.0, 247.0, 1.0],
    fg_wait: [245.0, 245.0, 247.0, 0.68],
    fg_off: [245.0, 245.0, 247.0, 0.42],
    fg_slash: [245.0, 245.0, 247.0, 0.78],
    fg_track: [245.0, 245.0, 247.0, 0.28],
    charging: [48.0, 209.0, 88.0, 1.0],
    warning: [255.0, 159.0, 10.0, 1.0],
    critical: [255.0, 69.0, 58.0, 1.0],
    on_warning: [24.0, 24.0, 26.0, 1.0],
    on_critical: [255.0, 255.0, 255.0, 1.0],
};

const LIGHT_PANEL: Palette = Palette {
    fg: [29.0, 29.0, 31.0, 1.0],
    fg_wait: [29.0, 29.0, 31.0, 0.62],
    fg_off: [29.0, 29.0, 31.0, 0.38],
    fg_slash: [29.0, 29.0, 31.0, 0.74],
    fg_track: [29.0, 29.0, 31.0, 0.24],
    charging: [36.0, 138.0, 61.0, 1.0],
    warning: [196.0, 96.0, 0.0, 1.0],
    critical: [215.0, 0.0, 21.0, 1.0],
    on_warning: [255.0, 255.0, 255.0, 1.0],
    on_critical: [255.0, 255.0, 255.0, 1.0],
};

/// Generates all 4 standard `HiDPI` ARGB32 pixmaps (`22, 32, 48, 64`).
#[cfg(any(unix, test))]
#[must_use]
pub fn render_icon_pixmap_set(
    visual: IconVisualState,
    dark_panel: bool,
) -> Vec<(i32, i32, Vec<u8>)> {
    ICON_SIZES
        .iter()
        .map(|&s| (s, s, render_icon_size_themed(visual, s, dark_panel)))
        .collect()
}

/// Renders one square straight-ARGB32 pixmap using dark-panel ink (default).
#[cfg(test)]
#[must_use]
pub fn render_icon_size(visual: IconVisualState, size_px: i32) -> Vec<u8> {
    render_icon_size_themed(visual, size_px, true)
}

/// Renders one square straight-ARGB32 pixmap (`[A, R, G, B]`) tuned for a dark or light panel.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_icon_size_themed(visual: IconVisualState, size_px: i32, dark_panel: bool) -> Vec<u8> {
    let pal = if dark_panel { DARK_PANEL } else { LIGHT_PANEL };
    let size = usize::try_from(size_px.clamp(12, 128)).unwrap_or(32);
    let ss = 2_usize;
    let hi = size * ss;
    #[allow(clippy::cast_precision_loss)]
    let hi_f = hi as f32;
    let aa = 1.6 / hi_f;

    let mut hi_buf = vec![[0.0_f32; 4]; hi * hi];
    let (bar_pct, bar_color) = battery_bar_spec(visual.primary, &pal);

    for y in 0..hi {
        #[allow(clippy::cast_precision_loss)]
        let ny = ((y as f32 + 0.5) / hi_f) * 2.0 - 1.0;
        for x in 0..hi {
            #[allow(clippy::cast_precision_loss)]
            let nx = ((x as f32 + 0.5) / hi_f) * 2.0 - 1.0;
            let mut col = [0.0_f32; 4];

            let d_pad = sd_gamepad(nx, ny);
            let d_cut = sd_cutouts(nx, ny);

            // Base silhouette: hollow outline for Waiting/Unsupported, solid otherwise.
            match visual.primary {
                PrimaryState::Waiting | PrimaryState::UnsupportedDetected => {
                    let stroke = (d_pad + 0.045).abs() - 0.068;
                    let a_pad = ((0.0 - stroke) / aa + 0.5).clamp(0.0, 1.0);
                    if a_pad > 0.0 {
                        col = [
                            pal.fg_wait[0],
                            pal.fg_wait[1],
                            pal.fg_wait[2],
                            pal.fg_wait[3] * a_pad,
                        ];
                    }
                }
                _ => {
                    let a_pad = ((0.0 - d_pad) / aa + 0.5).clamp(0.0, 1.0);
                    let a_cut = ((0.0 - d_cut) / aa + 0.5).clamp(0.0, 1.0);
                    let a_solid = a_pad * (1.0 - a_cut);
                    let base = if matches!(visual.primary, PrimaryState::Stopped) {
                        pal.fg_off
                    } else {
                        pal.fg
                    };
                    if a_solid > 0.0 {
                        col = [base[0], base[1], base[2], base[3] * a_solid];
                    }
                }
            }

            // Diagonal slash with transparent knockout gap for Stopped.
            if matches!(visual.primary, PrimaryState::Stopped) {
                let d_sl = sd_segment(nx, ny, -0.66, -0.74, 0.66, 0.60);
                let gap_a = ((0.125 - d_sl) / aa + 0.5).clamp(0.0, 1.0);
                col[3] *= 1.0 - gap_a;
                let sl_a = ((0.058 - d_sl) / aa + 0.5).clamp(0.0, 1.0);
                if sl_a > 0.0 {
                    col = blend_over(
                        col,
                        [
                            pal.fg_slash[0],
                            pal.fg_slash[1],
                            pal.fg_slash[2],
                            pal.fg_slash[3] * sl_a,
                        ],
                    );
                }
            }

            // Integrated micro battery capsule bar beneath the grips.
            if let Some((pct, fill_col)) = bar_pct.zip(bar_color) {
                let by = ny - 0.69;
                let d_bar = sd_rounded_box(nx, by, 0.52, 0.105, 0.105);
                let bar_a = ((0.0 - d_bar) / aa + 0.5).clamp(0.0, 1.0);
                if bar_a > 0.0 {
                    col = blend_over(
                        col,
                        [
                            pal.fg_track[0],
                            pal.fg_track[1],
                            pal.fg_track[2],
                            pal.fg_track[3] * bar_a,
                        ],
                    );
                    let frac = (f32::from(pct.min(100)) / 100.0).clamp(0.08, 1.0);
                    let fill_hw = 0.52 * frac;
                    let fill_cx = -0.52 + fill_hw;
                    let d_fill =
                        sd_rounded_box(nx - fill_cx, by, fill_hw, 0.105, fill_hw.min(0.105));
                    let fill_a = ((0.0 - d_fill) / aa + 0.5).clamp(0.0, 1.0) * bar_a;
                    if fill_a > 0.0 {
                        col = blend_over(
                            col,
                            [fill_col[0], fill_col[1], fill_col[2], fill_col[3] * fill_a],
                        );
                    }
                }
            }

            // Single bottom-right exception badge (max 1 badge, transparent knockout).
            if matches!(
                visual.primary,
                PrimaryState::Degraded | PrimaryState::UnsupportedDetected
            ) {
                let (cx, cy) = (0.56_f32, 0.48_f32);
                let d_bd = (nx - cx).hypot(ny - cy);
                let ko_a = ((0.40 - d_bd) / aa + 0.5).clamp(0.0, 1.0);
                col[3] *= 1.0 - ko_a;
                let bd_a = ((0.30 - d_bd) / aa + 0.5).clamp(0.0, 1.0);
                if bd_a > 0.0 {
                    let is_crit = matches!(visual.primary, PrimaryState::Degraded);
                    let bc = if is_crit { pal.critical } else { pal.warning };
                    let gc = if is_crit {
                        pal.on_critical
                    } else {
                        pal.on_warning
                    };
                    col = blend_over(col, [bc[0], bc[1], bc[2], bc[3] * bd_a]);
                    let d_glyph = if is_crit {
                        let bar = sd_rounded_box(nx - cx, ny - (cy - 0.065), 0.042, 0.095, 0.025);
                        let dot = (nx - cx).hypot(ny - (cy + 0.115)) - 0.045;
                        bar.min(dot)
                    } else {
                        let q_ring = ((nx - cx).hypot(ny - (cy - 0.082)) - 0.078).abs() - 0.036;
                        let q_open = ny > cy - 0.065 && nx < cx + 0.015;
                        let q_stem = sd_rounded_box(nx - cx, ny - (cy + 0.025), 0.034, 0.040, 0.02);
                        let q_dot = (nx - cx).hypot(ny - (cy + 0.128)) - 0.040;
                        (if q_open { q_ring + 10.0 } else { q_ring })
                            .min(q_stem)
                            .min(q_dot)
                    };
                    let ga = ((0.0 - d_glyph) / aa + 0.5).clamp(0.0, 1.0) * bd_a;
                    if ga > 0.0 {
                        col = blend_over(col, [gc[0], gc[1], gc[2], gc[3] * ga]);
                    }
                }
            }

            hi_buf[y * hi + x] = col;
        }
    }

    // 2x2 box downsample using premultiplied accumulation -> straight ARGB32 output.
    // Zero RGB when alpha == 0 to avoid dark edge halos on light taskbars.
    let mut out = vec![0_u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let mut pr = 0.0_f32;
            let mut pg = 0.0_f32;
            let mut pb = 0.0_f32;
            let mut pa = 0.0_f32;
            for dy in 0..ss {
                for dx in 0..ss {
                    let s = hi_buf[(y * ss + dy) * hi + (x * ss + dx)];
                    pr += s[0] * s[3];
                    pg += s[1] * s[3];
                    pb += s[2] * s[3];
                    pa += s[3];
                }
            }
            let avg_a = (pa * 0.25).clamp(0.0, 1.0);
            let idx = (y * size + x) * 4;
            if avg_a > 1e-4 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    out[idx] = (avg_a * 255.0).round() as u8;
                    out[idx + 1] = ((pr / pa).round().clamp(0.0, 255.0)) as u8;
                    out[idx + 2] = ((pg / pa).round().clamp(0.0, 255.0)) as u8;
                    out[idx + 3] = ((pb / pa).round().clamp(0.0, 255.0)) as u8;
                }
            }
        }
    }
    out
}

fn battery_bar_spec(primary: PrimaryState, pal: &Palette) -> (Option<u8>, Option<[f32; 4]>) {
    match primary {
        PrimaryState::RunningWireless {
            battery_pct: Some(p),
        } => (Some(p), Some(pal.fg)),
        PrimaryState::Charging {
            battery_pct,
            full: true,
        } => (Some(battery_pct.unwrap_or(100)), Some(pal.charging)),
        PrimaryState::Charging {
            battery_pct,
            full: false,
        } => (Some(battery_pct.unwrap_or(50)), Some(pal.charging)),
        PrimaryState::LowBattery {
            battery_pct,
            critical,
        } => (
            Some(battery_pct),
            Some(if critical { pal.critical } else { pal.warning }),
        ),
        _ => (None, None),
    }
}

fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b * (1.0 - h) + a * h - k * h * (1.0 - h)
}

fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_w - radius);
    let qy = py.abs() - (half_h - radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h)
}

fn sd_gamepad(nx: f32, ny: f32) -> f32 {
    let bridge = sd_rounded_box(nx, ny + 0.24, 0.53, 0.27, 0.21);
    let lg = sd_segment(nx, ny, -0.44, -0.14, -0.60, 0.24) - 0.18;
    let rg = sd_segment(nx, ny, 0.44, -0.14, 0.60, 0.24) - 0.18;
    smin(bridge, lg.min(rg), 0.15)
}

fn sd_cutouts(nx: f32, ny: f32) -> f32 {
    let h_arm = sd_rounded_box(nx + 0.34, ny + 0.24, 0.145, 0.052, 0.015);
    let v_arm = sd_rounded_box(nx + 0.34, ny + 0.24, 0.052, 0.145, 0.015);
    let b1 = (nx - 0.25).hypot(ny + 0.19) - 0.062;
    let b2 = (nx - 0.43).hypot(ny + 0.31) - 0.062;
    h_arm.min(v_arm).min(b1).min(b2)
}

fn blend_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let oa = sa + da * (1.0 - sa);
    if oa <= 1e-6 {
        return [0.0; 4];
    }
    let inv = 1.0 - sa;
    [
        (src[0] * sa + dst[0] * da * inv) / oa,
        (src[1] * sa + dst[1] * da * inv) / oa,
        (src[2] * sa + dst[2] * da * inv) / oa,
        oa,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmap_set_outputs_four_hidpi_sizes_and_distinct_states() {
        let base = IconVisualState {
            primary: PrimaryState::RunningWireless {
                battery_pct: Some(82),
            },
        };
        let set = render_icon_pixmap_set(base, true);
        assert_eq!(set.len(), 4);
        for (idx, &expected_px) in ICON_SIZES.iter().enumerate() {
            let (w, h, ref bytes) = set[idx];
            assert_eq!(w, expected_px);
            assert_eq!(h, expected_px);
            assert_eq!(
                bytes.len(),
                usize::try_from(expected_px * expected_px * 4).expect("len")
            );
            // Zero RGB wherever alpha == 0 so light panels never get dark fringes.
            for px in bytes.as_chunks::<4>().0 {
                if px[0] == 0 {
                    assert_eq!(px, &[0, 0, 0, 0]);
                }
            }
        }

        let degraded = IconVisualState {
            primary: PrimaryState::Degraded,
        };
        let wired = IconVisualState {
            primary: PrimaryState::RunningWired,
        };
        let waiting = IconVisualState {
            primary: PrimaryState::Waiting,
        };
        let charging = IconVisualState {
            primary: PrimaryState::Charging {
                battery_pct: Some(64),
                full: false,
            },
        };
        let low = IconVisualState {
            primary: PrimaryState::LowBattery {
                battery_pct: 18,
                critical: false,
            },
        };
        let critical = IconVisualState {
            primary: PrimaryState::LowBattery {
                battery_pct: 8,
                critical: true,
            },
        };
        let unsup = IconVisualState {
            primary: PrimaryState::UnsupportedDetected,
        };
        assert!(degraded.needs_attention());
        assert!(critical.needs_attention());
        assert!(!low.needs_attention());
        assert!(!unsup.needs_attention());
        assert!(!base.needs_attention());

        let b32 = render_icon_size(base, 32);
        assert_ne!(b32, render_icon_size(degraded, 32));
        assert_ne!(b32, render_icon_size(wired, 32));
        assert_ne!(b32, render_icon_size(waiting, 32));
        assert_ne!(b32, render_icon_size(charging, 32));
        assert_ne!(b32, render_icon_size(low, 32));
        assert_ne!(b32, render_icon_size(critical, 32));
        assert_ne!(b32, render_icon_size(unsup, 32));
        assert_ne!(b32, render_icon_size(IconVisualState::default(), 32));
        // Dark and light panel palettes produce distinct ink colors.
        assert_ne!(b32, render_icon_size_themed(base, 32, false));
    }
}
