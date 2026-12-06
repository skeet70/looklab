// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{DOMAIN_AXES, HessianRow, JointRow, JointRowPenalty, JointRowSecond};

pub(super) struct Projection<'a> {
    pub(super) joint_of: &'a [u32],
    pub(super) tone_increments: &'a super::ToneIncrements,
    pub(super) image_of: &'a [u32],
    pub(super) outer_count: usize,
    pub(super) border_count: usize,
    pub(super) residual_start: usize,
    pub(super) data_scale: f64,
    pub(super) second: bool,
}

impl Projection<'_> {
    pub(super) fn project(&self, row: &HessianRow) -> Option<JointRow> {
        let data_scale = self.data_scale;
        let exact_present = row
            .penalty
            .iter()
            .flatten()
            .any(|value| *value * data_scale != 0.0);
        let gn_present = row
            .penalty_gn
            .iter()
            .flatten()
            .any(|value| *value * data_scale != 0.0);
        let penalty_present = exact_present || gn_present;
        let mut penalty_values = Vec::new();
        if penalty_present {
            penalty_values.reserve(
                row.columns.len() * DOMAIN_AXES
                    + JointRowPenalty::MATRIX * (exact_present as usize + gn_present as usize),
            );
        }
        let mut columns = Vec::with_capacity(row.columns.len());
        let mut robust_terms = Vec::with_capacity(row.columns.len());
        let mut layers = Vec::new();
        let mut layer_weights = Vec::new();
        let mut layer_slopes = Vec::new();
        if self.second {
            layers.reserve(row.columns.len());
            layer_weights.reserve(row.columns.len());
            layer_slopes.reserve(row.columns.len());
        }
        for (index, (global, derivative)) in row.columns.iter().enumerate() {
            let joint = self.joint_of[*global as usize];
            if joint != u32::MAX {
                columns.push((joint, *derivative));
                robust_terms.push(row.robust_terms[index]);
                if penalty_present {
                    penalty_values.extend_from_slice(&row.axis_terms[index]);
                }
                if self.second {
                    layers.push(row.layers[index]);
                    layer_weights.push(row.layer_weights[index]);
                    layer_slopes.push(row.layer_slopes[index]);
                }
            }
        }
        if !self.tone_increments.is_empty() {
            debug_assert!(!self.second);
            for (index, (global, derivative)) in row.columns.iter().enumerate() {
                let Some(beta) = self.tone_increments.beta(*global as usize) else {
                    continue;
                };
                let joint = self.joint_of[beta];
                if joint == u32::MAX {
                    continue;
                }
                if let Some(position) = columns.iter().position(|(column, _)| *column == joint) {
                    for (transformed, raw) in columns[position].1.iter_mut().zip(derivative) {
                        *transformed -= raw;
                    }
                    robust_terms[position] -= row.robust_terms[index];
                    if penalty_present {
                        let start = position * DOMAIN_AXES;
                        for (transformed, raw) in penalty_values[start..start + DOMAIN_AXES]
                            .iter_mut()
                            .zip(&row.axis_terms[index])
                        {
                            *transformed -= raw;
                        }
                    }
                } else {
                    columns.push((joint, derivative.map(|value| -value)));
                    robust_terms.push(-row.robust_terms[index]);
                    if penalty_present {
                        penalty_values.extend(row.axis_terms[index].map(|value| -value));
                    }
                }
            }
        }
        if exact_present {
            for entries in &row.penalty {
                for value in entries {
                    penalty_values.push(*value * data_scale);
                }
            }
        }
        if gn_present {
            for entries in &row.penalty_gn {
                for value in entries {
                    penalty_values.push(*value * data_scale);
                }
            }
        }
        let mut residual_columns = Vec::with_capacity(row.residual_columns.len());
        for (global, derivative, robust_term, axis) in &row.residual_columns {
            let joint = self.joint_of[*global as usize];
            if joint != u32::MAX {
                residual_columns.push((
                    joint - self.residual_start as u32,
                    *derivative,
                    *robust_term,
                    *axis,
                ));
            }
        }
        if columns.is_empty() && residual_columns.is_empty() {
            return None;
        }
        let image = columns.iter().find_map(|(joint, _)| {
            let index = *joint as usize;
            (index >= self.outer_count + self.border_count).then(|| self.image_of[index])
        });
        let penalty = penalty_present
            .then(|| JointRowPenalty::from_flat(penalty_values, exact_present, gn_present));
        let second_payload = self.second.then(|| {
            let mut scaled = Box::new([0.0_f64; 81]);
            for (value, source) in scaled.iter_mut().zip(row.second.iter()) {
                *value = source * data_scale;
            }
            Box::new(JointRowSecond {
                layers,
                layer_weights,
                layer_slopes,
                motion: row.motion.map(|value| value * data_scale),
                tint: row.tint,
                prediction: scaled,
            })
        });
        Some(JointRow {
            columns,
            image,
            residual_columns,
            weight: row.weight * data_scale,
            observed: row.observed,
            robust_terms,
            robust: row.robust * data_scale,
            penalty,
            second: second_payload,
        })
    }
}
