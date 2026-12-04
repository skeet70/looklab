// SPDX-License-Identifier: AGPL-3.0-or-later
//! Trust-radius update shared by the analytic and positive step models.

use crate::TrustRadius;

/// Consecutive boundary steps with ratio above 0.75 a model must take before it expands again
/// to a radius whose candidate failed right after an expansion.
const RETRY_STREAK: u8 = 3;

/// One evaluated candidate, as its own model's radius update sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RadiusEvidence {
    pub ratio: f64,
    /// Metric norm of the realized step.
    pub metric_norm: f64,
    /// The candidate passed `candidate_passes`.
    pub acceptable: bool,
}

/// Radius history of one step model.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RadiusMemory {
    /// Radius whose candidate failed right after an expansion, until the model expands to it again.
    rejected: Option<TrustRadius>,
    streak: u8,
    /// The last update expanded the radius.
    expanded: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StepMemory {
    pub analytic: RadiusMemory,
    pub positive: RadiusMemory,
}

impl RadiusMemory {
    /// Next radius after an attempt at `current`; `evidence` is `None` when the model produced
    /// no candidate.
    pub(crate) fn adapt(
        &mut self,
        current: TrustRadius,
        evidence: Option<RadiusEvidence>,
    ) -> TrustRadius {
        let expanded = core::mem::take(&mut self.expanded);
        let shrunk = current.shrink(0.25).unwrap_or(current);
        let Some(evidence) = evidence else {
            self.streak = 0;
            return shrunk;
        };
        if !evidence.acceptable {
            if expanded {
                self.rejected = Some(current);
            }
            self.streak = 0;
            return shrunk;
        }
        let ratio = evidence.ratio;
        let next = if !ratio.is_finite() || ratio < 0.25 {
            self.streak = 0;
            shrunk
        } else if ratio > 0.75
            && evidence.metric_norm.is_finite()
            && evidence.metric_norm >= 0.8 * current.get()
        {
            self.expand(current)
        } else {
            self.streak = 0;
            current
        };
        self.expanded = next.get() > current.get();
        next
    }

    fn expand(&mut self, current: TrustRadius) -> TrustRadius {
        let Some(expanded) = current.expand(2.0) else {
            return current;
        };
        match self.rejected {
            Some(rejected) if expanded.get() >= rejected.get() => {
                self.streak += 1;
                if self.streak < RETRY_STREAK {
                    return current;
                }
                self.rejected = None;
                self.streak = 0;
                expanded
            }
            _ => expanded,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radius(value: f64) -> TrustRadius {
        TrustRadius::checked(value).unwrap()
    }

    fn accepted(ratio: f64, metric_norm: f64) -> Option<RadiusEvidence> {
        Some(RadiusEvidence {
            ratio,
            metric_norm,
            acceptable: true,
        })
    }

    fn rejected() -> Option<RadiusEvidence> {
        Some(RadiusEvidence {
            ratio: -1.0,
            metric_norm: 1.0,
            acceptable: false,
        })
    }

    #[test]
    fn ratio_thresholds_shrink_hold_and_expand() {
        let mut memory = RadiusMemory::default();
        let current = radius(1.0);
        assert_eq!(memory.adapt(current, rejected()).get(), 0.25);
        assert_eq!(memory.adapt(current, None).get(), 0.25);
        assert_eq!(memory.adapt(current, accepted(0.1, 1.0)).get(), 0.25);
        assert_eq!(memory.adapt(current, accepted(0.5, 1.0)).get(), 1.0);
        assert_eq!(memory.adapt(current, accepted(0.9, 0.5)).get(), 1.0);
        assert_eq!(memory.adapt(current, accepted(0.9, 0.8)).get(), 2.0);
    }

    /// Rejected candidates within `steps` accepted steps of a model whose candidates fail at
    /// radius 2 and succeed with ratio 0.9 on the boundary below it.
    fn rejections_over(steps: usize) -> usize {
        let mut memory = RadiusMemory::default();
        let mut current = radius(1.0);
        let mut count = 0;
        let mut accepted_steps = 0;
        while accepted_steps < steps {
            let evidence = if current.get() >= 2.0 {
                count += 1;
                rejected()
            } else {
                accepted_steps += 1;
                accepted(0.9, current.get())
            };
            current = memory.adapt(current, evidence);
        }
        count
    }

    #[test]
    fn a_radius_rejected_after_an_expansion_is_retried_after_a_streak() {
        let mut memory = RadiusMemory::default();
        let mut current = memory.adapt(radius(1.0), accepted(0.9, 1.0));
        current = memory.adapt(current, rejected());
        assert_eq!(current.get(), 0.5);
        current = memory.adapt(current, accepted(0.9, current.get()));
        assert_eq!(current.get(), 1.0);
        for _ in 1..RETRY_STREAK {
            current = memory.adapt(current, accepted(0.9, current.get()));
            assert_eq!(current.get(), 1.0, "expanded to the rejected radius early");
        }
        current = memory.adapt(current, accepted(0.9, current.get()));
        assert_eq!(current.get(), 2.0);
        assert!(rejections_over(40) <= 40 / (usize::from(RETRY_STREAK) + 1));
    }

    #[test]
    fn a_rejection_without_a_preceding_expansion_leaves_expansion_free() {
        let mut memory = RadiusMemory::default();
        let mut current = memory.adapt(radius(4.0), rejected());
        current = memory.adapt(current, accepted(0.9, current.get()));
        current = memory.adapt(current, accepted(0.9, current.get()));
        assert_eq!(current.get(), 4.0);
    }

    #[test]
    fn an_interior_or_middling_step_restarts_the_streak() {
        let mut memory = RadiusMemory::default();
        let mut current = memory.adapt(radius(2.0), accepted(0.9, 2.0));
        current = memory.adapt(current, rejected());
        current = memory.adapt(current, accepted(0.9, current.get()));
        assert_eq!(current.get(), 2.0);
        for _ in 0..10 {
            current = memory.adapt(current, accepted(0.9, current.get()));
            current = memory.adapt(current, accepted(0.5, current.get()));
            assert_eq!(current.get(), 2.0);
        }
    }
}
