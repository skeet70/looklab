// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cell::Cell;

use super::cached_row::CachedRow;
use super::{FrozenRows, JointRow, RowCurvature, SolveFailure};
use crate::fit::JointRowSource;
use crate::row_cache::RowCache;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowSourceStats {
    pub(crate) cache_budget: usize,
    pub(crate) cache_bytes: usize,
    pub(crate) cached_rows: usize,
    pub(crate) native_rows: usize,
    pub(crate) assembly_curvature_rows: usize,
    pub(crate) cached_row_visits: u64,
    pub(crate) regenerated_linear_rows: u64,
    pub(crate) regenerated_curvature_rows: u64,
    pub(crate) failed_visits: u64,
}

pub(super) struct ComponentRowSource {
    frozen: FrozenRows,
    cache: RowCache<CachedRow>,
    stats: Cell<RowSourceStats>,
}

impl ComponentRowSource {
    pub(super) fn new(
        frozen: FrozenRows,
        cache: RowCache<CachedRow>,
        assembly_curvature_rows: usize,
    ) -> Self {
        let stats = RowSourceStats {
            cache_budget: cache.budget(),
            cache_bytes: cache.bytes(),
            cached_rows: cache.len(),
            native_rows: cache.total_rows(),
            assembly_curvature_rows,
            ..RowSourceStats::default()
        };
        Self {
            frozen,
            cache,
            stats: Cell::new(stats),
        }
    }

    pub(super) fn stats(&self) -> RowSourceStats {
        self.stats.get()
    }

    pub(super) fn add_robust(
        &self,
        direction: &[f64],
        out: &mut [f64],
    ) -> Result<(), SolveFailure> {
        self.visit_full(false, &mut |row, _| {
            let mut projection = 0.0_f64;
            for ((column, _), term) in row.columns.iter().zip(&row.robust_terms) {
                projection += term * direction[*column as usize];
            }
            let radial = row.robust * projection;
            for ((column, _), term) in row.columns.iter().zip(&row.robust_terms) {
                out[*column as usize] += radial * term;
            }
        })
    }

    pub(super) fn add_analytic(
        &self,
        direction: &[f64],
        out: &mut [f64],
        raw_direction: &mut [f64],
        raw_out: &mut [f64],
        scratch: &mut crate::predict::CurvatureScratch,
    ) -> bool {
        let start = self.cache.len();
        if !self.frozen.concurrent(self.frozen.sample_count() - start) {
            return self
                .visit_while(true, &mut |_, row| {
                    row.is_none_or(|row| {
                        add_curvature(row, direction, out, raw_direction, raw_out, scratch)
                    })
                })
                .is_ok();
        }
        let mut stats = self.stats.get();
        let cached_ok = self.cache.try_visit(&mut |row: &CachedRow| {
            stats.cached_row_visits += 1;
            row.curvature.as_ref().is_none_or(|row| {
                add_curvature(row, direction, out, raw_direction, raw_out, scratch)
            })
        });
        let raw_len = self.frozen.raw_len();
        let result = if cached_ok {
            self.frozen.try_map_from(
                start,
                true,
                &|| {
                    (
                        vec![0.0_f64; raw_len],
                        vec![0.0_f64; raw_len],
                        crate::predict::CurvatureScratch::default(),
                    )
                },
                &|(raw_direction, raw_out, scratch), evaluated| match &evaluated.curvature {
                    Some(row) => {
                        contract_curvature(row, direction, raw_direction, raw_out, scratch).then(
                            || {
                                row.raw_to_joint
                                    .iter()
                                    .chain(&row.firmware_raw)
                                    .map(|(raw, joint)| (*joint, raw_out[*raw as usize]))
                                    .chain(
                                        row.negated_raw
                                            .iter()
                                            .map(|(raw, joint)| (*joint, -raw_out[*raw as usize])),
                                    )
                                    .collect::<Vec<_>>()
                            },
                        )
                    }
                    None => Some(Vec::new()),
                },
                &mut |terms| {
                    stats.regenerated_curvature_rows += 1;
                    for (joint, value) in terms {
                        out[joint as usize] += value;
                    }
                    Some(())
                },
            )
        } else {
            None
        };
        if result.is_none() {
            stats.failed_visits += 1;
        }
        self.stats.set(stats);
        result.is_some()
    }

    pub(super) fn visit_full(
        &self,
        curvature: bool,
        visitor: &mut dyn FnMut(&JointRow, Option<&RowCurvature>),
    ) -> Result<(), SolveFailure> {
        self.visit_while(curvature, &mut |row, second| {
            visitor(row, second);
            true
        })
    }

    fn visit_while(
        &self,
        curvature: bool,
        visitor: &mut dyn FnMut(&JointRow, Option<&RowCurvature>) -> bool,
    ) -> Result<(), SolveFailure> {
        let mut stats = self.stats.get();
        let cached_ok = self.cache.try_visit(&mut |row: &CachedRow| {
            stats.cached_row_visits += 1;
            visitor(&row.row, row.curvature.as_ref())
        });
        let result = if cached_ok {
            self.frozen
                .try_visit_from(self.cache.len(), curvature, &mut |evaluated| {
                    if curvature {
                        stats.regenerated_curvature_rows += 1;
                    } else {
                        stats.regenerated_linear_rows += 1;
                    }
                    visitor(&evaluated.row, evaluated.curvature.as_ref()).then_some(())
                })
        } else {
            None
        };
        if result.is_none() {
            stats.failed_visits += 1;
        }
        self.stats.set(stats);
        result.ok_or(SolveFailure::Nonfinite)
    }
}

impl JointRowSource for ComponentRowSource {
    fn visit(&self, visitor: &mut dyn FnMut(&JointRow)) -> Result<(), SolveFailure> {
        self.visit_full(false, &mut |row, _| visitor(row))
    }

    fn visit_image(
        &self,
        image: u32,
        visitor: &mut dyn FnMut(&JointRow),
    ) -> Result<(), SolveFailure> {
        self.visit_full(false, &mut |row, _| {
            if row.image == Some(image) {
                visitor(row);
            }
        })
    }

    fn row_count(&self) -> usize {
        self.stats.get().native_rows
    }
}

fn add_curvature(
    row: &RowCurvature,
    direction: &[f64],
    out: &mut [f64],
    raw_direction: &mut [f64],
    raw_out: &mut [f64],
    scratch: &mut crate::predict::CurvatureScratch,
) -> bool {
    if !contract_curvature(row, direction, raw_direction, raw_out, scratch) {
        return false;
    }
    for (raw, joint) in row.raw_to_joint.iter().chain(&row.firmware_raw) {
        out[*joint as usize] += raw_out[*raw as usize];
    }
    for (raw, joint) in &row.negated_raw {
        out[*joint as usize] -= raw_out[*raw as usize];
    }
    true
}

/// Writes the row's raw curvature product into `raw_out` at its mapped raw indices; `false` when
/// it fails or is not finite.
fn contract_curvature(
    row: &RowCurvature,
    direction: &[f64],
    raw_direction: &mut [f64],
    raw_out: &mut [f64],
    scratch: &mut crate::predict::CurvatureScratch,
) -> bool {
    for index in row.curvature.touched() {
        raw_direction[index] = 0.0;
        raw_out[index] = 0.0;
    }
    for (raw, _) in row.raw_to_joint.iter().chain(&row.firmware_raw) {
        raw_direction[*raw as usize] = 0.0;
        raw_out[*raw as usize] = 0.0;
    }
    for (raw, joint) in &row.raw_to_joint {
        raw_direction[*raw as usize] += direction[*joint as usize];
    }
    for (raw, joint) in &row.firmware_raw {
        raw_direction[*raw as usize] += direction[*joint as usize];
    }
    for (raw, joint) in &row.negated_raw {
        raw_direction[*raw as usize] -= direction[*joint as usize];
    }
    if row.curvature.prepare_scratch(scratch).is_err() {
        return false;
    }
    if row
        .curvature
        .add_hvp_unchecked(raw_direction, raw_out, scratch)
        .is_err()
    {
        return false;
    }
    row.curvature
        .touched()
        .all(|index| raw_out[index].is_finite())
        && row
            .raw_to_joint
            .iter()
            .chain(&row.firmware_raw)
            .all(|(raw, _)| raw_out[*raw as usize].is_finite())
}
