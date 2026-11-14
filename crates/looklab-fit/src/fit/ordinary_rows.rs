// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use crate::predict::{CurvatureError, SampleCurvature};
use crate::problem::{FrozenProblemRows, FrozenRow, HessianRow, ResidualSample};
use crate::row_cache::{DerivativeBudget, HeapBytes, RowCache};

use super::{
    AnalyticFailure, JointRow, JointRowAccumulator, JointRowSource, ResidualMask, SolveFailure,
};

#[derive(PartialEq)]
pub(super) struct Binding {
    pub(super) joint_of: Vec<u32>,
    pub(super) image_of: Rc<Vec<u32>>,
    pub(super) images: usize,
    pub(super) outer_count: usize,
    pub(super) border_count: usize,
    pub(super) residual_start: usize,
    pub(super) data_scale: f64,
    pub(super) second: bool,
}

impl Binding {
    fn project(&self, row: &HessianRow) -> Option<JointRow> {
        super::row_source::Projection {
            joint_of: &self.joint_of,
            image_of: &self.image_of,
            outer_count: self.outer_count,
            border_count: self.border_count,
            residual_start: self.residual_start,
            data_scale: self.data_scale,
            second: self.second,
        }
        .project(row)
    }
}

struct CachedRow {
    joint: Option<JointRow>,
    robust: f64,
    terms: Vec<(u32, f64)>,
    curvature: Option<SampleCurvature>,
    residual: Option<ResidualSample>,
}

impl HeapBytes for CachedRow {
    fn heap_bytes(&self) -> usize {
        self.joint.as_ref().map_or(0, JointRow::heap_bytes)
            + self.terms.capacity() * core::mem::size_of::<(u32, f64)>()
            + self
                .curvature
                .as_ref()
                .map_or(0, SampleCurvature::heap_bytes)
    }
}

fn robust_entries(row: &HessianRow) -> Vec<(u32, f64)> {
    let mut entries = Vec::with_capacity(row.columns.len() + row.residual_columns.len());
    for ((global, _), term) in row.columns.iter().zip(&row.robust_terms) {
        entries.push((*global, *term));
    }
    for (global, _, term, _) in &row.residual_columns {
        entries.push((*global, *term));
    }
    entries
}

#[derive(Default)]
struct ImageRows {
    cached: Vec<usize>,
    regenerated: Vec<usize>,
}

struct BoundCache {
    binding: Rc<Binding>,
    rows: RowCache<CachedRow>,
    images: Vec<ImageRows>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub(super) rows: usize,
    pub(super) initial_curvature_rows: usize,
    pub(super) cache_budget: usize,
    pub(super) cache_bytes: usize,
    pub(super) cached_rows: usize,
    pub(super) cached_visits: u64,
    pub(super) regenerated_linear_rows: u64,
    pub(super) regenerated_curvature_rows: u64,
    pub(super) failed_visits: u64,
}

pub(crate) struct OrdinaryRows {
    frozen: FrozenProblemRows,
    samples: Vec<usize>,
    image_samples: Vec<Vec<usize>>,
    diagonal: Vec<f64>,
    support: Vec<f64>,
    mask: Option<ResidualMask>,
    budget: Arc<DerivativeBudget>,
    cache: RefCell<Option<BoundCache>>,
    stats: Cell<Stats>,
}

impl OrdinaryRows {
    pub(super) fn new(
        frozen: FrozenProblemRows,
        samples: Vec<usize>,
        image_samples: Vec<Vec<usize>>,
        diagonal: Vec<f64>,
        support: Vec<f64>,
        initial_curvature_rows: usize,
        budget: Arc<DerivativeBudget>,
    ) -> Self {
        let stats = Stats {
            rows: samples.len(),
            initial_curvature_rows,
            ..Stats::default()
        };
        let mask = (!support.is_empty()).then(|| ResidualMask::from_support(&support));
        Self {
            frozen,
            samples,
            image_samples,
            diagonal,
            support,
            mask,
            budget,
            cache: RefCell::new(None),
            stats: Cell::new(stats),
        }
    }

    pub(super) fn row_count(&self) -> usize {
        self.samples.len()
    }

    pub(super) fn has_analytic(&self) -> bool {
        self.stats.get().initial_curvature_rows == self.samples.len()
    }

    pub(super) fn diagonal(&self) -> &[f64] {
        &self.diagonal
    }

    pub(super) fn residual_support(&self) -> &[f64] {
        &self.support
    }

    pub(super) fn residual_mask(&self) -> Option<&ResidualMask> {
        self.mask.as_ref()
    }

    pub(super) fn stats(&self) -> Stats {
        let mut stats = self.stats.get();
        if let Some(cache) = self.cache.borrow().as_ref() {
            stats.cache_budget = cache.rows.budget();
            stats.cache_bytes = cache.rows.bytes();
            stats.cached_rows = cache.rows.len();
        }
        stats
    }

    fn cached_visit(&self) {
        let mut stats = self.stats.get();
        stats.cached_visits += 1;
        self.stats.set(stats);
    }

    fn failure(&self, error: AnalyticFailure) -> AnalyticFailure {
        let mut stats = self.stats.get();
        stats.failed_visits += 1;
        self.stats.set(stats);
        error
    }

    fn regenerate(
        &self,
        samples: &[usize],
        curvature: bool,
        visitor: &mut dyn FnMut(FrozenRow) -> Result<(), AnalyticFailure>,
    ) -> Result<(), AnalyticFailure> {
        let mut error = None;
        let success = self
            .frozen
            .try_visit_samples(samples, curvature, &mut |row| {
                let mut stats = self.stats.get();
                if row.row.curvature.is_some() {
                    stats.regenerated_curvature_rows += 1;
                } else {
                    stats.regenerated_linear_rows += 1;
                }
                self.stats.set(stats);
                match visitor(row) {
                    Ok(()) => Some(()),
                    Err(failure) => {
                        error = Some(failure);
                        None
                    }
                }
            });
        if success.is_some() {
            Ok(())
        } else {
            Err(self.failure(error.unwrap_or(AnalyticFailure::Prediction(CurvatureError::Domain))))
        }
    }

    pub(super) fn bind(
        self: &Rc<Self>,
        binding: Rc<Binding>,
        accumulator: &mut JointRowAccumulator,
        robust: bool,
    ) -> Result<Rc<MetricRows>, SolveFailure> {
        if self.cache.borrow().is_none() {
            let mut rows = RowCache::with_budget(Arc::clone(&self.budget), self.samples.len());
            let mut images: Vec<ImageRows> =
                (0..binding.images).map(|_| ImageRows::default()).collect();
            let mut joint_rows = 0;
            let mut ordinal = 0;
            self.regenerate(&self.samples, true, &mut |mut row| {
                let joint = binding.project(&row.row);
                let image = joint.as_ref().and_then(|row| row.image);
                if let Some(joint) = &joint {
                    accumulator.push(joint, robust);
                    joint_rows += 1;
                }
                let terms = if row.row.curvature.is_some() {
                    robust_entries(&row.row)
                } else {
                    Vec::new()
                };
                rows.push(CachedRow {
                    joint,
                    robust: row.row.robust,
                    terms,
                    curvature: row.row.curvature.take(),
                    residual: row.residual,
                });
                if let Some(image) = image {
                    let image = &mut images[image as usize];
                    if ordinal < rows.len() {
                        image.cached.push(ordinal);
                    } else {
                        image.regenerated.push(row.sample_index);
                    }
                }
                ordinal += 1;
                Ok(())
            })
            .map_err(|_| SolveFailure::Nonfinite)?;
            *self.cache.borrow_mut() = Some(BoundCache {
                binding: Rc::clone(&binding),
                rows,
                images,
            });
            return Ok(Rc::new(MetricRows {
                owner: Rc::clone(self),
                binding,
                compatible: true,
                rows: joint_rows,
                images: None,
            }));
        }
        let compatible = self
            .cache
            .borrow()
            .as_ref()
            .is_some_and(|cache| *cache.binding == *binding);
        let mut rows = 0;
        let mut images = (!compatible).then(|| {
            (0..binding.images)
                .map(|_| Vec::new())
                .collect::<Vec<Vec<usize>>>()
        });
        if compatible {
            self.visit_joint(&binding, true, &mut |row| {
                accumulator.push(row, robust);
                rows += 1;
            })?;
        } else {
            self.regenerate(&self.samples, false, &mut |row| {
                if let Some(joint) = binding.project(&row.row) {
                    if let Some(image) = joint.image {
                        images.as_mut().expect("image identity lists")[image as usize]
                            .push(row.sample_index);
                    }
                    accumulator.push(&joint, robust);
                    rows += 1;
                }
                Ok(())
            })
            .map_err(|_| SolveFailure::Nonfinite)?;
        }
        Ok(Rc::new(MetricRows {
            owner: Rc::clone(self),
            binding,
            compatible,
            rows,
            images,
        }))
    }

    fn visit_joint(
        &self,
        binding: &Binding,
        compatible: bool,
        visitor: &mut dyn FnMut(&JointRow),
    ) -> Result<(), SolveFailure> {
        let cache = self.cache.borrow();
        let start = if compatible {
            let cache = cache.as_ref().ok_or(SolveFailure::Nonfinite)?;
            cache.rows.try_visit(&mut |row| {
                self.cached_visit();
                if let Some(joint) = &row.joint {
                    visitor(joint);
                }
                true
            });
            cache.rows.len()
        } else {
            0
        };
        self.regenerate(&self.samples[start..], false, &mut |row| {
            if let Some(joint) = binding.project(&row.row) {
                visitor(&joint);
            }
            Ok(())
        })
        .map_err(|_| SolveFailure::Nonfinite)
    }

    fn visit_image(
        &self,
        binding: &Binding,
        compatible: bool,
        images: Option<&[Vec<usize>]>,
        image: u32,
        visitor: &mut dyn FnMut(&JointRow),
    ) -> Result<(), SolveFailure> {
        let cache = self.cache.borrow();
        if compatible {
            let cache = cache.as_ref().ok_or(SolveFailure::Nonfinite)?;
            let Some(image) = cache.images.get(image as usize) else {
                return Err(SolveFailure::Nonfinite);
            };
            for ordinal in &image.cached {
                let row = cache.rows.get(*ordinal).ok_or(SolveFailure::Nonfinite)?;
                self.cached_visit();
                if let Some(joint) = &row.joint {
                    visitor(joint);
                }
            }
            self.regenerate(&image.regenerated, false, &mut |row| {
                if let Some(joint) = binding.project(&row.row) {
                    visitor(&joint);
                }
                Ok(())
            })
            .map_err(|_| SolveFailure::Nonfinite)
        } else {
            let samples = images
                .and_then(|images| images.get(image as usize))
                .ok_or(SolveFailure::Nonfinite)?;
            self.regenerate(samples, false, &mut |row| {
                if let Some(joint) = binding.project(&row.row) {
                    visitor(&joint);
                }
                Ok(())
            })
            .map_err(|_| SolveFailure::Nonfinite)
        }
    }

    pub(super) fn visit_raw(
        &self,
        image: Option<usize>,
        visitor: &mut dyn FnMut(&HessianRow) -> bool,
    ) -> Result<(), AnalyticFailure> {
        let samples = match image {
            Some(image) => self
                .image_samples
                .get(image)
                .ok_or(AnalyticFailure::MissingPrediction)?
                .as_slice(),
            None => &self.samples,
        };
        self.regenerate(samples, true, &mut |row| {
            if visitor(&row.row) {
                Ok(())
            } else {
                Err(AnalyticFailure::Prediction(CurvatureError::NonFinite))
            }
        })
    }

    pub(super) fn visit_residual(
        &self,
        visitor: &mut dyn FnMut(&ResidualSample),
    ) -> Result<(), SolveFailure> {
        let cache = self.cache.borrow();
        let mut missing = false;
        let start = if let Some(cache) = cache.as_ref() {
            let complete = cache.rows.try_visit(&mut |row| {
                self.cached_visit();
                match &row.residual {
                    Some(sample) => visitor(sample),
                    None => missing = true,
                }
                !missing
            });
            if !complete {
                return Err(SolveFailure::Nonfinite);
            }
            cache.rows.len()
        } else {
            0
        };
        self.regenerate(&self.samples[start..], false, &mut |row| {
            let sample = row
                .residual
                .as_ref()
                .ok_or(AnalyticFailure::MissingPrediction)?;
            visitor(sample);
            Ok(())
        })
        .map_err(|_| SolveFailure::Nonfinite)
    }

    pub(super) fn visit_analytic(
        &self,
        visitor: &mut dyn FnMut(
            &[(u32, f64)],
            f64,
            &SampleCurvature,
        ) -> Result<(), AnalyticFailure>,
    ) -> Result<(), AnalyticFailure> {
        let cache = self.cache.borrow();
        let mut error = None;
        let start = if let Some(cache) = cache.as_ref() {
            let complete = cache.rows.try_visit(&mut |row| {
                self.cached_visit();
                let result = row
                    .curvature
                    .as_ref()
                    .ok_or(AnalyticFailure::MissingPrediction)
                    .and_then(|curvature| visitor(&row.terms, row.robust, curvature));
                if let Err(failure) = result {
                    error = Some(failure);
                    false
                } else {
                    true
                }
            });
            if !complete {
                return Err(self.failure(error.expect("failed analytic visit")));
            }
            cache.rows.len()
        } else {
            0
        };
        self.regenerate(&self.samples[start..], true, &mut |row| {
            let curvature = row
                .row
                .curvature
                .as_ref()
                .ok_or(AnalyticFailure::MissingPrediction)?;
            let terms = robust_entries(&row.row);
            visitor(&terms, row.row.robust, curvature)
        })
    }
}

impl Drop for OrdinaryRows {
    fn drop(&mut self) {
        if super::fit_diag() {
            let stats = self.stats();
            eprintln!(
                "fit derivative rows {} initial_curvature_rows {} cache_budget {} cache_bytes {} cached_rows {} cached_visits {} regenerated_linear_rows {} regenerated_curvature_rows {} failed_visits {}",
                stats.rows,
                stats.initial_curvature_rows,
                stats.cache_budget,
                stats.cache_bytes,
                stats.cached_rows,
                stats.cached_visits,
                stats.regenerated_linear_rows,
                stats.regenerated_curvature_rows,
                stats.failed_visits,
            );
        }
    }
}

pub(super) struct MetricRows {
    owner: Rc<OrdinaryRows>,
    binding: Rc<Binding>,
    compatible: bool,
    rows: usize,
    images: Option<Vec<Vec<usize>>>,
}

impl JointRowSource for MetricRows {
    fn visit(&self, visitor: &mut dyn FnMut(&JointRow)) -> Result<(), SolveFailure> {
        self.owner
            .visit_joint(&self.binding, self.compatible, visitor)
    }

    fn visit_image(
        &self,
        image: u32,
        visitor: &mut dyn FnMut(&JointRow),
    ) -> Result<(), SolveFailure> {
        self.owner.visit_image(
            &self.binding,
            self.compatible,
            self.images.as_deref(),
            image,
            visitor,
        )
    }

    fn row_count(&self) -> usize {
        self.rows
    }
}
