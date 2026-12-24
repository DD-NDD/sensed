//! Single-channel trigger arbitration across dual-trigger games.
//!
//! Hardware packets carrying one trigger channel per subframe (`Left`, `Right`,
//! `Both`, or `Mute`) use this arbiter to resolve overlapping LT/RT effects.

use sensed_core::TriggerRoute;

/// Dual-trigger arbitration policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DualPolicy {
    /// Energy-normalized equal-weight mix (`Both`, `0.5 / 0.5`).
    Mix,
    /// Energy-normalized asymmetric mix prioritizing bursts (`lw + rw == 1.0`).
    WeightedMix,
    /// Exclusive side ownership with burst preemption.
    #[default]
    Priority,
    /// Firmware-offloaded static effect mode when supported by the driver.
    Firmware,
}

/// Per-block trigger activity snapshot supplied to [`TriggerArbiter`].
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ArbiterInput {
    /// Left trigger has non-zero output samples.
    pub left_active: bool,
    /// Right trigger has non-zero output samples.
    pub right_active: bool,
    /// Left and right sample buffers are identical.
    pub identical: bool,
    /// Left side is currently playing a discrete burst (e.g. weapon recoil).
    pub left_burst: bool,
    /// Right side is currently playing a discrete burst.
    pub right_burst: bool,
}

/// Result of one arbitration decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArbiterDecision {
    /// Selected trigger route.
    pub route: TriggerRoute,
    /// Left mixing weight (`0.0..=1.0`).
    pub left_weight: f32,
    /// Right mixing weight (`0.0..=1.0`).
    pub right_weight: f32,
}

/// Stateful arbiter selecting route and energy-normalized blend weights for one 8 ms block.
#[derive(Debug, Clone, Default)]
pub struct TriggerArbiter {
    owner: Option<TriggerRoute>,
}

impl TriggerArbiter {
    /// Creates a zero-initialized trigger arbiter.
    #[must_use]
    pub const fn new() -> Self {
        Self { owner: None }
    }

    /// Resolves LT/RT overlap according to `policy`.
    pub fn decide(&mut self, policy: DualPolicy, input: ArbiterInput) -> ArbiterDecision {
        match (input.left_active, input.right_active) {
            (false, false) => {
                self.owner = None;
                ArbiterDecision {
                    route: TriggerRoute::Mute,
                    left_weight: 0.0,
                    right_weight: 0.0,
                }
            }
            (true, false) => {
                self.owner = Some(TriggerRoute::Left);
                ArbiterDecision {
                    route: TriggerRoute::Left,
                    left_weight: 1.0,
                    right_weight: 0.0,
                }
            }
            (false, true) => {
                self.owner = Some(TriggerRoute::Right);
                ArbiterDecision {
                    route: TriggerRoute::Right,
                    left_weight: 0.0,
                    right_weight: 1.0,
                }
            }
            (true, true) if input.identical => {
                self.owner = Some(TriggerRoute::Both);
                ArbiterDecision {
                    route: TriggerRoute::Both,
                    left_weight: 1.0,
                    right_weight: 0.0,
                }
            }
            (true, true) => match policy {
                DualPolicy::Mix | DualPolicy::Firmware => {
                    self.owner = Some(TriggerRoute::Both);
                    ArbiterDecision {
                        route: TriggerRoute::Both,
                        left_weight: 0.5,
                        right_weight: 0.5,
                    }
                }
                DualPolicy::WeightedMix => {
                    self.owner = Some(TriggerRoute::Both);
                    let (lw, rw) = match (input.left_burst, input.right_burst) {
                        (true, false) => (0.74, 0.26),
                        (false, true) => (0.26, 0.74),
                        _ => (0.50, 0.50),
                    };
                    ArbiterDecision {
                        route: TriggerRoute::Both,
                        left_weight: lw,
                        right_weight: rw,
                    }
                }
                DualPolicy::Priority => {
                    let chosen = if input.right_burst && !input.left_burst {
                        TriggerRoute::Right
                    } else if input.left_burst && !input.right_burst {
                        TriggerRoute::Left
                    } else {
                        match self.owner {
                            Some(TriggerRoute::Left) => TriggerRoute::Left,
                            _ => TriggerRoute::Right,
                        }
                    };
                    self.owner = Some(chosen);
                    let (lw, rw) = if chosen == TriggerRoute::Left {
                        (1.0, 0.0)
                    } else {
                        (0.0, 1.0)
                    };
                    ArbiterDecision {
                        route: chosen,
                        left_weight: lw,
                        right_weight: rw,
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_mix_normalizes_weights_and_prioritizes_burst() {
        let mut arb = TriggerArbiter::default();
        let d = arb.decide(
            DualPolicy::WeightedMix,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: false,
                left_burst: false,
                right_burst: true,
            },
        );
        assert_eq!(d.route, TriggerRoute::Both);
        assert!((d.right_weight - 0.74).abs() < 1e-6);
        assert!((d.left_weight - 0.26).abs() < 1e-6);
        assert!((d.left_weight + d.right_weight - 1.0).abs() < 1e-6);

        let both = arb.decide(
            DualPolicy::WeightedMix,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: false,
                left_burst: true,
                right_burst: true,
            },
        );
        assert!((both.left_weight + both.right_weight - 1.0).abs() < 1e-6);
    }

    #[test]
    fn priority_preempts_to_burst_side() {
        let mut arb = TriggerArbiter::default();
        let d = arb.decide(
            DualPolicy::Priority,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: false,
                left_burst: false,
                right_burst: true,
            },
        );
        assert_eq!(d.route, TriggerRoute::Right);
    }

    #[test]
    fn priority_normalizes_both_owner_after_identical_tick() {
        let mut arb = TriggerArbiter::default();
        let identical = arb.decide(
            DualPolicy::Priority,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: true,
                left_burst: false,
                right_burst: false,
            },
        );
        assert_eq!(identical.route, TriggerRoute::Both);

        let next = arb.decide(
            DualPolicy::Priority,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: false,
                left_burst: false,
                right_burst: false,
            },
        );
        assert_eq!(next.route, TriggerRoute::Right);
        assert!((next.left_weight - 0.0).abs() < 1e-6);
        assert!((next.right_weight - 1.0).abs() < 1e-6);

        let identical_again = arb.decide(
            DualPolicy::Priority,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: true,
                left_burst: false,
                right_burst: false,
            },
        );
        assert_eq!(identical_again.route, TriggerRoute::Both);

        let both_bursts = arb.decide(
            DualPolicy::Priority,
            ArbiterInput {
                left_active: true,
                right_active: true,
                identical: false,
                left_burst: true,
                right_burst: true,
            },
        );
        assert!(matches!(
            both_bursts.route,
            TriggerRoute::Left | TriggerRoute::Right
        ));
        let expected_weights = if both_bursts.route == TriggerRoute::Left {
            (1.0, 0.0)
        } else {
            (0.0, 1.0)
        };
        assert!((both_bursts.left_weight - expected_weights.0).abs() < 1e-6);
        assert!((both_bursts.right_weight - expected_weights.1).abs() < 1e-6);
    }
}
