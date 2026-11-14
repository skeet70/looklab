// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{DOMAIN_AXES, FamilyBlock, JointGroup, JointRow, dot3, look_penalty_entries};

#[derive(Clone, Copy)]
enum Coordinate {
    None,
    Dense { group: usize, local: usize },
    Residual { group: usize },
    Firmware { group: usize, local: usize },
}

pub(super) struct GroupAccumulator {
    groups: Vec<JointGroup>,
    widths: Vec<usize>,
    coordinates: Vec<Coordinate>,
    row_columns: Vec<Vec<(usize, usize)>>,
    active: Vec<usize>,
    look_groups: Vec<Vec<usize>>,
    residual_groups: Vec<usize>,
}

impl GroupAccumulator {
    pub(super) fn new(families: &[FamilyBlock], dim: usize) -> Self {
        let mut result = Self {
            groups: Vec::new(),
            widths: Vec::new(),
            coordinates: vec![Coordinate::None; dim],
            row_columns: Vec::new(),
            active: Vec::new(),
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
        let group = self.groups.len();
        self.groups.push(JointGroup {
            start,
            matrix: vec![0.0; width * width],
        });
        self.widths.push(width);
        self.row_columns.push(Vec::new());
        group
    }

    pub(super) fn push(&mut self, row: &JointRow) {
        for group in self.active.drain(..) {
            self.row_columns[group].clear();
        }
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            match self.coordinates[*joint as usize] {
                Coordinate::None => {}
                Coordinate::Residual { group } => {
                    self.groups[group].matrix[0] += row.weight * dot3(*derivative, *derivative);
                }
                Coordinate::Dense { group, local } | Coordinate::Firmware { group, local } => {
                    let columns = &mut self.row_columns[group];
                    // Firmware assembly historically selects only the first column for each slot.
                    if matches!(
                        self.coordinates[*joint as usize],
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
            let width = self.widths[group];
            let columns = &self.row_columns[group];
            for &(left_local, left_position) in columns {
                for &(right_local, right_position) in columns {
                    let mut curvature = 0.0;
                    if let (Some(gn), Some(payload)) = (gn, penalty) {
                        let left_axis = payload.axis(left_position);
                        let right_axis = payload.axis(right_position);
                        for (axis, left_axis) in left_axis.iter().enumerate() {
                            if *left_axis == 0.0 {
                                continue;
                            }
                            for (other, right_axis) in right_axis.iter().enumerate() {
                                curvature +=
                                    gn[axis * DOMAIN_AXES + other] * left_axis * right_axis;
                            }
                        }
                    }
                    self.groups[group].matrix[left_local * width + right_local] += row.weight
                        * dot3(row.columns[left_position].1, row.columns[right_position].1)
                        + curvature;
                }
            }
        }
    }

    pub(super) fn finish(mut self, families: &[FamilyBlock]) -> Vec<JointGroup> {
        for (family, groups) in families.iter().zip(&self.look_groups) {
            let entries = look_penalty_entries(&family.layout, &family.lambdas);
            for &index in groups {
                let group = &mut self.groups[index];
                let width = self.widths[index];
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
        for group in self.residual_groups {
            self.groups[group].matrix[0] = self.groups[group].matrix[0].max(1e-12);
        }
        self.groups
    }
}
