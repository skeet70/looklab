// SPDX-License-Identifier: AGPL-3.0-or-later

//! Frozen residual projection source: a bounded prefix cache followed by direct
//! regeneration. Sample identities stay in their original selection order, and a
//! failed regeneration stops the visit instead of dropping records.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use looklab_model::basis::RESIDUAL_COEFS;

use crate::layout::Params;
use crate::problem::{
    ActiveColumns, FrozenProblemRows, HessianRows, IntentFilter, Problem, ResidualSample,
};
use crate::row_cache::{DerivativeBudget, HeapBytes, RowCache};

use super::{ResidualMask, add_residual_diagonal, add_residual_support};

/// `ResidualSample` is entirely inline; only the cache directory and its blocks
/// own heap storage.
impl HeapBytes for ResidualSample {
    fn heap_bytes(&self) -> usize {
        0
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub(super) rows: usize,
    pub(super) cache_budget: usize,
    pub(super) cache_bytes: usize,
    pub(super) cached_rows: usize,
    pub(super) cached_visits: u64,
    pub(super) regenerated_rows: u64,
    pub(super) failed_visits: u64,
}

pub(super) struct Builder {
    frozen: FrozenProblemRows,
    samples: Vec<usize>,
    diagonal: Vec<f64>,
    support: Vec<f64>,
    cache: RowCache<ResidualSample>,
}

impl Builder {
    pub(super) fn new(
        problem: &Problem,
        params: &Params,
        active: ActiveColumns,
        neutral_only: bool,
        intents: IntentFilter,
        rows: HessianRows,
    ) -> Self {
        // The same upper bound the streamed pass uses for its selected IDs.
        let capacity = if matches!(rows, HessianRows::All) {
            problem.samples.len()
        } else {
            problem.hessian.len()
        };
        let frozen = problem.freeze_residual_rows(params, active, neutral_only, intents, rows);
        let budget: Arc<DerivativeBudget> = problem.cache_budget();
        Self {
            frozen,
            samples: Vec::with_capacity(capacity),
            diagonal: vec![0.0_f64; RESIDUAL_COEFS],
            support: vec![0.0_f64; RESIDUAL_COEFS],
            cache: RowCache::with_budget(budget, capacity),
        }
    }

    /// Cache admission is prefix-only; once the cache seals, later samples are
    /// regenerated on visit.
    pub(super) fn push(&mut self, sample_index: usize, sample: ResidualSample) {
        add_residual_diagonal(&sample, &mut self.diagonal);
        add_residual_support(&sample, &mut self.support);
        self.samples.push(sample_index);
        self.cache.push(sample);
    }

    pub(super) fn finish(self) -> ResidualRows {
        let Self {
            frozen,
            samples,
            diagonal,
            support,
            cache,
        } = self;
        let mask = ResidualMask::from_support(&support);
        drop(support);
        let stats = Stats {
            rows: samples.len(),
            ..Stats::default()
        };
        ResidualRows {
            frozen,
            samples,
            diagonal,
            mask,
            cache: RefCell::new(Some(cache)),
            stats: Cell::new(stats),
        }
    }
}

pub(crate) struct ResidualRows {
    frozen: FrozenProblemRows,
    samples: Vec<usize>,
    diagonal: Vec<f64>,
    mask: ResidualMask,
    cache: RefCell<Option<RowCache<ResidualSample>>>,
    stats: Cell<Stats>,
}

impl ResidualRows {
    /// Returns `false` at the first evaluator or callback failure; no selected
    /// record is skipped or reordered.
    pub(super) fn visit(&self, visitor: &mut dyn FnMut(&ResidualSample) -> bool) -> bool {
        let start = match self.cache.borrow().as_ref() {
            Some(cache) => {
                let complete = cache.try_visit(&mut |sample| {
                    self.cached_visit();
                    visitor(sample)
                });
                if !complete {
                    self.failed_visit();
                    return false;
                }
                cache.len()
            }
            None => 0,
        };
        self.regenerate_from(start, visitor)
    }

    pub(super) fn diagonal(&self) -> &[f64] {
        &self.diagonal
    }

    pub(super) fn residual_mask(&self) -> &ResidualMask {
        &self.mask
    }

    /// The frozen definition and original selected identities stay intact, so
    /// later visits regenerate the whole selected set.
    pub(super) fn release_cache(&self) {
        let _ = self.cache.take();
    }

    pub(super) fn stats(&self) -> Stats {
        let mut stats = self.stats.get();
        if let Some(cache) = self.cache.borrow().as_ref() {
            stats.cache_budget = cache.budget();
            stats.cache_bytes = cache.bytes();
            stats.cached_rows = cache.len();
        }
        stats
    }

    fn regenerate_from(
        &self,
        start: usize,
        visitor: &mut dyn FnMut(&ResidualSample) -> bool,
    ) -> bool {
        let success = self
            .frozen
            .try_visit_residual_samples(&self.samples[start..], &mut |_, sample| {
                self.regenerated_visit();
                if visitor(&sample) { Some(()) } else { None }
            });
        if success.is_some() {
            true
        } else {
            self.failed_visit();
            false
        }
    }

    fn cached_visit(&self) {
        let mut stats = self.stats.get();
        stats.cached_visits += 1;
        self.stats.set(stats);
    }

    fn regenerated_visit(&self) {
        let mut stats = self.stats.get();
        stats.regenerated_rows += 1;
        self.stats.set(stats);
    }

    fn failed_visit(&self) {
        let mut stats = self.stats.get();
        stats.failed_visits += 1;
        self.stats.set(stats);
    }
}

impl Drop for ResidualRows {
    fn drop(&mut self) {
        if super::fit_diag() {
            let stats = self.stats();
            eprintln!(
                "fit residual rows {} cache_budget {} cache_bytes {} cached_rows {} cached_visits {} regenerated_rows {} failed_visits {}",
                stats.rows,
                stats.cache_budget,
                stats.cache_bytes,
                stats.cached_rows,
                stats.cached_visits,
                stats.regenerated_rows,
                stats.failed_visits,
            );
        }
    }
}
