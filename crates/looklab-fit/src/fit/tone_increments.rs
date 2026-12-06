// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_model::realization::{ResponseComponent, tone_feature};

use crate::layout::{Bound, Layout};
use crate::problem::Problem;

const NONNEGATIVE: Bound = Bound {
    lower: 0.0,
    upper: f64::INFINITY,
};

/// Each tone response replaces its stored `D` with a solver coordinate `s = β + D`.
#[derive(Clone, Default, PartialEq)]
pub(super) struct ToneIncrements {
    response_start: usize,
    beta: Vec<Option<usize>>,
}

impl ToneIncrements {
    pub(super) fn new(problem: &Problem) -> Self {
        let mut beta: Vec<_> = problem
            .parameter_ids
            .iter()
            .map(|id| {
                if id.component == ResponseComponent::Tone {
                    tone_feature(id.feature)
                        .beta
                        .map(|k| problem.layout.tone_beta.start + k)
                } else {
                    None
                }
            })
            .collect();
        if !beta.iter().any(Option::is_some) {
            beta = Vec::new();
        }
        Self {
            response_start: problem.layout.response.start,
            beta,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.beta.is_empty()
    }

    pub(super) fn beta(&self, global: usize) -> Option<usize> {
        *self.beta.get(global.checked_sub(self.response_start)?)?
    }

    pub(super) fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.beta
            .iter()
            .enumerate()
            .filter_map(|(index, beta)| beta.map(|beta| (self.response_start + index, beta)))
    }

    pub(super) fn project(&self, theta: &mut [f64]) -> bool {
        let mut changed = false;
        for (delta, beta) in self.pairs() {
            if theta[delta] < -theta[beta] {
                theta[delta] = -theta[beta];
                changed = true;
            }
        }
        changed
    }

    pub(super) fn value(&self, theta: &[f64], global: usize) -> f64 {
        self.beta(global)
            .map_or(theta[global], |beta| theta[global] + theta[beta])
    }

    pub(super) fn bound(&self, layout: &Layout, global: usize) -> Option<Bound> {
        if self.beta(global).is_some() {
            Some(NONNEGATIVE)
        } else {
            layout.bound(global)
        }
    }

    pub(super) fn pack_step(&self, raw: &mut [f64], globals: &[usize], direction: &[f64]) {
        for (delta, _) in self.pairs() {
            raw[delta] = 0.0;
        }
        for (&global, &step) in globals.iter().zip(direction) {
            raw[global] = step;
        }
        for (delta, beta) in self.pairs() {
            raw[delta] -= raw[beta];
        }
    }

    pub(super) fn transpose(&self, raw: &mut [f64]) {
        for (delta, beta) in self.pairs() {
            raw[beta] -= raw[delta];
        }
    }

    pub(super) fn land(
        &self,
        layout: &Layout,
        globals: &[usize],
        current: &[f64],
        trial: &mut [f64],
        step: impl IntoIterator<Item = f64>,
    ) {
        for (delta, beta) in self.pairs() {
            trial[delta] = current[delta] + current[beta];
        }
        for (&global, step) in globals.iter().zip(step) {
            trial[global] = self.value(current, global) + step;
        }
        layout.project(trial);
        for (delta, beta) in self.pairs() {
            trial[delta] = NONNEGATIVE.project(trial[delta]) - trial[beta];
        }
    }

    pub(super) fn applied_step(
        &self,
        globals: &[usize],
        current: &[f64],
        trial: &[f64],
        out: &mut [f64],
    ) {
        for (&global, delta) in globals.iter().zip(out) {
            *delta = self.value(trial, global) - self.value(current, global);
        }
    }

    /// Half the β floor bounds the shared part of the response ridge `(s − β)²`.
    pub(super) fn lower_floor(&self, layout: &Layout, floor: &mut [f64], joint_of: &[u32]) {
        if self.is_empty() {
            return;
        }
        for beta in layout.tone_beta.clone() {
            let Some(joint) = coordinate(joint_of[beta]) else {
                continue;
            };
            let count = self
                .pairs()
                .filter(|(_, candidate)| *candidate == beta)
                .count();
            if count == 0 {
                continue;
            }
            let share = floor[joint] / (2.0 * count as f64);
            floor[joint] *= 0.5;
            for (delta, _) in self.pairs().filter(|(_, candidate)| *candidate == beta) {
                if let Some(delta) = coordinate(joint_of[delta]) {
                    let precision = floor[delta];
                    if precision > 0.0 {
                        floor[delta] = precision * share / (precision + share);
                    }
                }
            }
        }
    }
}

fn coordinate(joint: u32) -> Option<usize> {
    (joint != u32::MAX).then_some(joint as usize)
}
