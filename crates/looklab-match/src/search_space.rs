// SPDX-License-Identifier: AGPL-3.0-or-later
//! The settings a search may recommend for one realization (docs/04 §3).

use looklab_schema::Affects;

use crate::error::{MatchError, Result};
use crate::model::MatchModel;
use crate::settings::Plan;

/// The largest product of candidate counts one `affects` group may enumerate.
pub const MAX_GROUP_COMBINATIONS: usize = 1 << 20;

/// Per plan control, the value indices the search may choose: the default and every value
/// with evidence in the realization's CRM support. Every value of a fixed-response control
/// (an exposure-compensation step) is a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchSpace {
    values: Vec<Vec<usize>>,
}

impl SearchSpace {
    pub fn new(plan: &Plan, model: &MatchModel) -> Self {
        let crm = &model.crm;
        let mut values: Vec<Vec<usize>> = plan
            .domains
            .iter()
            .map(|domain| vec![domain.default])
            .collect();
        for control in plan.stage_controls() {
            let domain = &plan.domains[control];
            let key = &domain.key;
            let estimated = crm.controls.iter().any(|entry| &entry.key == key)
                || crm.wb.controls.iter().any(|entry| &entry.key == key)
                || crm.exposure.modes.iter().any(|mode| &mode.control == key);
            values[control] = if model.has_fixed_exposure(key) {
                (0..domain.values.len()).collect()
            } else if estimated {
                let observed = crm.support.observed(key);
                (0..domain.values.len())
                    .filter(|&value| {
                        value == domain.default
                            || observed.is_some_and(|support| {
                                support.observed.contains(&domain.values[value])
                            })
                    })
                    .collect()
            } else {
                vec![domain.default]
            };
        }
        Self { values }
    }

    /// Ascending value indices, including the default.
    pub fn values(&self, control: usize) -> &[usize] {
        &self.values[control]
    }

    /// A plan control the search keeps at its default for lack of an assessed alternative.
    pub fn is_fixed(&self, control: usize) -> bool {
        self.values[control].len() < 2
    }

    /// Controls with alternatives, joined when they share an `affects` entry directly or
    /// through another control; groups and members follow the solve-plan order.
    ///
    /// # Errors
    /// A group whose candidate product exceeds [`MAX_GROUP_COMBINATIONS`].
    pub fn groups(&self, plan: &Plan) -> Result<Vec<Vec<usize>>> {
        let free: Vec<usize> = plan
            .stage_controls()
            .filter(|control| !self.is_fixed(*control))
            .collect();
        let mut group_of: Vec<usize> = (0..free.len()).collect();
        for left in 0..free.len() {
            for right in left + 1..free.len() {
                let shared = plan.controls[free[left]]
                    .affects
                    .iter()
                    .any(|affect: &Affects| plan.controls[free[right]].affects.contains(affect));
                if shared {
                    let (keep, merge) = (group_of[left], group_of[right]);
                    if keep != merge {
                        for entry in &mut group_of {
                            if *entry == merge {
                                *entry = keep;
                            }
                        }
                    }
                }
            }
        }
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        for (slot, control) in free.iter().enumerate() {
            match groups.iter_mut().find(|(id, _)| *id == group_of[slot]) {
                Some((_, members)) => members.push(*control),
                None => groups.push((group_of[slot], vec![*control])),
            }
        }
        let mut out = Vec::with_capacity(groups.len());
        for (_, members) in groups {
            let combinations = members.iter().try_fold(1_usize, |product, control| {
                product.checked_mul(self.values[*control].len())
            });
            match combinations {
                Some(count) if count <= MAX_GROUP_COMBINATIONS => out.push(members),
                _ => {
                    return Err(MatchError::SearchGroupTooLarge {
                        controls: members
                            .iter()
                            .map(|control| plan.key(*control).to_string())
                            .collect(),
                        budget: MAX_GROUP_COMBINATIONS,
                    });
                }
            }
        }
        Ok(out)
    }
}
