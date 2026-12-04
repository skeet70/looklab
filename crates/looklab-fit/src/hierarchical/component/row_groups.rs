// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{DOMAIN_AXES, FamilyBlock, JointGroup, JointRow, dot3, look_penalty_entries};

#[derive(Clone, Copy)]
enum Coordinate {
    None,
    Dense { group: usize, local: usize },
    Residual { group: usize },
    Firmware { group: usize, local: usize },
}

/// Preconditioner group of every joint coordinate.
pub(super) struct GroupLayout {
    starts: Vec<usize>,
    widths: Vec<usize>,
    coordinates: Vec<Coordinate>,
    look_groups: Vec<Vec<usize>>,
    residual_groups: Vec<usize>,
}

/// One row's additions to the group matrices, `(group, flat index, value)` in accumulation order.
pub(super) type GroupContributions = Vec<(u32, u32, f64)>;

impl GroupLayout {
    pub(super) fn new(families: &[FamilyBlock], dim: usize) -> Self {
        let mut result = Self {
            starts: Vec::new(),
            widths: Vec::new(),
            coordinates: vec![Coordinate::None; dim],
            look_groups: Vec::with_capacity(families.len()),
            residual_groups: Vec::new(),
        };
        for family in families {
            let mut look_groups = Vec::new();
            for (local_start, local_end) in [
                (family.layout.tone_c0, family.layout.tone_beta.end),
                (family.layout.tint_a.start, family.layout.tint_b.end),
                (family.layout.g.start, family.layout.g.end),
                (family.layout.r.start, family.layout.r.end),
                (family.layout.lambda.start, family.layout.lambda.end),
            ] {
                let mut positions = family
                    .look_coords
                    .iter()
                    .enumerate()
                    .filter(|(_, local)| **local >= local_start && **local < local_end)
                    .map(|(position, _)| position);
                let Some(first) = positions.next() else {
                    continue;
                };
                let width = 1 + positions.count();
                let start = family.start + first;
                let group = result.add_group(start, width);
                look_groups.push(group);
                for local in 0..width {
                    result.coordinates[start + local] = Coordinate::Dense { group, local };
                }
            }
            result.look_groups.push(look_groups);
            for (position, local) in family.look_coords.iter().enumerate() {
                if *local < family.layout.residual.start {
                    continue;
                }
                let joint = family.start + position;
                let group = result.add_group(joint, 1);
                result.coordinates[joint] = Coordinate::Residual { group };
                result.residual_groups.push(group);
            }
            for (_, range) in &family.firmware {
                let group = result.add_group(range[0], 2);
                for (local, joint) in range.iter().enumerate() {
                    result.coordinates[*joint] = Coordinate::Firmware { group, local };
                }
            }
        }
        result
    }

    fn add_group(&mut self, start: usize, width: usize) -> usize {
        self.starts.push(start);
        self.widths.push(width);
        self.starts.len() - 1
    }

    /// The additions [`GroupAccumulator::push`] makes for `row`, in the same order.
    pub(super) fn contributions(&self, row: &JointRow) -> GroupContributions {
        let mut contributions = Vec::new();
        // `(group, local, position)` of each dense or firmware column, in column order.
        let mut selected: Vec<(usize, usize, usize)> = Vec::new();
        let mut active: Vec<usize> = Vec::new();
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            match self.coordinates[*joint as usize] {
                Coordinate::None => {}
                Coordinate::Residual { group } => {
                    contributions.push((
                        group as u32,
                        0,
                        row.weight * dot3(*derivative, *derivative),
                    ));
                }
                Coordinate::Dense { group, local } => {
                    if !active.contains(&group) {
                        active.push(group);
                    }
                    selected.push((group, local, position));
                }
                Coordinate::Firmware { group, local } => {
                    if selected
                        .iter()
                        .any(|(other, existing, _)| *other == group && *existing == local)
                    {
                        continue;
                    }
                    if !active.contains(&group) {
                        active.push(group);
                    }
                    selected.push((group, local, position));
                }
            }
        }
        let penalty = row.penalty.as_ref();
        let gn = penalty.and_then(|penalty| penalty.gn());
        for &group in &active {
            let width = self.widths[group];
            let columns = selected.iter().filter(|(other, _, _)| *other == group);
            for &(_, left_local, left_position) in columns.clone() {
                for &(_, right_local, right_position) in columns.clone() {
                    let curvature = match (gn, penalty) {
                        (Some(gn), Some(payload)) => penalty_curvature(
                            gn,
                            payload.axis(left_position),
                            payload.axis(right_position),
                        ),
                        _ => 0.0,
                    };
                    contributions.push((
                        group as u32,
                        (left_local * width + right_local) as u32,
                        row.weight
                            * dot3(row.columns[left_position].1, row.columns[right_position].1)
                            + curvature,
                    ));
                }
            }
        }
        contributions
    }
}

fn penalty_curvature(gn: &[f64], left: &[f64], right: &[f64]) -> f64 {
    let mut curvature = 0.0;
    for (axis, left_axis) in left.iter().enumerate() {
        if *left_axis == 0.0 {
            continue;
        }
        for (other, right_axis) in right.iter().enumerate() {
            curvature += gn[axis * DOMAIN_AXES + other] * left_axis * right_axis;
        }
    }
    curvature
}

pub(super) struct GroupAccumulator {
    matrices: Vec<Vec<f64>>,
    row_columns: Vec<Vec<(usize, usize)>>,
    active: Vec<usize>,
}

impl GroupAccumulator {
    pub(super) fn new(layout: &GroupLayout) -> Self {
        Self {
            matrices: layout
                .widths
                .iter()
                .map(|width| vec![0.0; width * width])
                .collect(),
            row_columns: vec![Vec::new(); layout.widths.len()],
            active: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, layout: &GroupLayout, row: &JointRow) {
        for group in self.active.drain(..) {
            self.row_columns[group].clear();
        }
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            match layout.coordinates[*joint as usize] {
                Coordinate::None => {}
                Coordinate::Residual { group } => {
                    self.matrices[group][0] += row.weight * dot3(*derivative, *derivative);
                }
                Coordinate::Dense { group, local } | Coordinate::Firmware { group, local } => {
                    let columns = &mut self.row_columns[group];
                    // Firmware assembly historically selects only the first column for each slot.
                    if matches!(
                        layout.coordinates[*joint as usize],
                        Coordinate::Firmware { .. }
                    ) && columns.iter().any(|(existing, _)| *existing == local)
                    {
                        continue;
                    }
                    if columns.is_empty() {
                        self.active.push(group);
                    }
                    columns.push((local, position));
                }
            }
        }
        let penalty = row.penalty.as_ref();
        let gn = penalty.and_then(|penalty| penalty.gn());
        for &group in &self.active {
            let width = layout.widths[group];
            let columns = &self.row_columns[group];
            for &(left_local, left_position) in columns {
                for &(right_local, right_position) in columns {
                    let curvature = match (gn, penalty) {
                        (Some(gn), Some(payload)) => penalty_curvature(
                            gn,
                            payload.axis(left_position),
                            payload.axis(right_position),
                        ),
                        _ => 0.0,
                    };
                    self.matrices[group][left_local * width + right_local] += row.weight
                        * dot3(row.columns[left_position].1, row.columns[right_position].1)
                        + curvature;
                }
            }
        }
    }

    pub(super) fn apply(&mut self, contributions: &GroupContributions) {
        for &(group, index, value) in contributions {
            self.matrices[group as usize][index as usize] += value;
        }
    }

    pub(super) fn finish(self, layout: &GroupLayout, families: &[FamilyBlock]) -> Vec<JointGroup> {
        let mut groups: Vec<JointGroup> = layout
            .starts
            .iter()
            .zip(self.matrices)
            .map(|(start, matrix)| JointGroup {
                start: *start,
                matrix,
            })
            .collect();
        for (family, family_groups) in families.iter().zip(&layout.look_groups) {
            let entries = look_penalty_entries(&family.layout, &family.lambdas);
            for &index in family_groups {
                let group = &mut groups[index];
                let width = layout.widths[index];
                for &(row, column, value) in &entries {
                    let row_joint = family.look_joint[row];
                    let column_joint = family.look_joint[column];
                    if row_joint == u32::MAX || column_joint == u32::MAX {
                        continue;
                    }
                    let row_joint = row_joint as usize;
                    let column_joint = column_joint as usize;
                    if row_joint >= group.start
                        && row_joint < group.start + width
                        && column_joint >= group.start
                        && column_joint < group.start + width
                    {
                        group.matrix
                            [(row_joint - group.start) * width + (column_joint - group.start)] +=
                            value;
                    }
                }
            }
        }
        for &group in &layout.residual_groups {
            groups[group].matrix[0] = groups[group].matrix[0].max(1e-12);
        }
        groups
    }
}
