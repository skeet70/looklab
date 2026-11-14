// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) const DERIVATIVE_CACHE_BYTES: usize = 256 * 1024 * 1024;
const BLOCK_ROWS: usize = 32;

pub(crate) struct DerivativeBudget {
    limit: usize,
    used: AtomicUsize,
}

impl DerivativeBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    fn remaining(&self) -> usize {
        self.limit - self.used.load(Ordering::Relaxed)
    }

    fn reserve(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|total| *total <= self.limit)
            })
            .is_ok()
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// Reserve the requested storage before allocating it, then reconcile the
/// allocator's actual capacity against the reservation. Returns the allocation
/// and its admitted bytes, or drops the allocation and releases its reservation
/// when the actual capacity cannot be covered.
fn reserve_vec<T>(budget: &DerivativeBudget, capacity: usize) -> Option<(Vec<T>, usize)> {
    let requested = capacity.checked_mul(core::mem::size_of::<T>())?;
    if !budget.reserve(requested) {
        return None;
    }
    let vec = Vec::with_capacity(capacity);
    let actual = vec.capacity() * core::mem::size_of::<T>();
    if actual > requested {
        if !budget.reserve(actual - requested) {
            drop(vec);
            budget.release(requested);
            return None;
        }
    } else {
        budget.release(requested - actual);
    }
    Some((vec, actual))
}

/// Owned heap capacities beyond the inline record, excluding allocator overhead.
/// Capacities must stay fixed while a record is cached.
pub(crate) trait HeapBytes {
    fn heap_bytes(&self) -> usize;
}

struct Block<T> {
    rows: Vec<T>,
}

/// Consumers retain this prefix and regenerate only its suffix.
pub(crate) struct RowCache<T> {
    blocks: Vec<Block<T>>,
    budget: Arc<DerivativeBudget>,
    bytes: usize,
    rows: usize,
    total_rows: usize,
    sealed: bool,
}

impl<T: HeapBytes> RowCache<T> {
    #[cfg(test)]
    pub(crate) fn new(budget: usize, total_rows: usize) -> Self {
        Self::with_budget(Arc::new(DerivativeBudget::new(budget)), total_rows)
    }

    pub(crate) fn with_budget(budget: Arc<DerivativeBudget>, total_rows: usize) -> Self {
        assert!(
            core::mem::size_of::<T>() > 0,
            "cache records must have storage"
        );
        let maximum_rows = total_rows.min(budget.remaining() / core::mem::size_of::<T>());
        let maximum_blocks = maximum_rows.div_ceil(BLOCK_ROWS);
        let Some((blocks, bytes)) = reserve_vec(&budget, maximum_blocks) else {
            return Self {
                blocks: Vec::new(),
                budget,
                bytes: 0,
                rows: 0,
                total_rows,
                sealed: true,
            };
        };
        Self {
            blocks,
            budget,
            bytes,
            rows: 0,
            total_rows,
            sealed: maximum_blocks == 0,
        }
    }

    pub(crate) fn push(&mut self, row: T) {
        if self.sealed {
            return;
        }
        let heap = row.heap_bytes();
        let Some(available) = self.budget.remaining().checked_sub(heap) else {
            self.sealed = true;
            return;
        };
        let full = self.blocks.last().is_none_or(|block| {
            block.rows.len() == BLOCK_ROWS || block.rows.len() == block.rows.capacity()
        });
        if full {
            // `get` addresses rows through whole blocks, so a short block may
            // only ever be terminal: seal instead of appending past it.
            if self
                .blocks
                .last()
                .is_some_and(|block| block.rows.len() != BLOCK_ROWS)
            {
                self.sealed = true;
                return;
            }
            if self.blocks.len() == self.blocks.capacity() {
                self.sealed = true;
                return;
            }
            let capacity = BLOCK_ROWS
                .min(self.total_rows - self.rows)
                .min(available / core::mem::size_of::<T>());
            if capacity == 0 {
                self.sealed = true;
                return;
            }
            let Some((rows, allocation)) = reserve_vec(&self.budget, capacity) else {
                self.sealed = true;
                return;
            };
            if !self.budget.reserve(heap) {
                drop(rows);
                self.budget.release(allocation);
                self.sealed = true;
                return;
            }
            self.bytes += allocation;
            self.blocks.push(Block { rows });
        } else if !self.budget.reserve(heap) {
            self.sealed = true;
            return;
        }
        self.bytes += heap;
        self.rows += 1;
        self.blocks
            .last_mut()
            .expect("cache block allocated")
            .rows
            .push(row);
    }

    pub(crate) fn try_visit(&self, visitor: &mut dyn FnMut(&T) -> bool) -> bool {
        for block in &self.blocks {
            for row in &block.rows {
                if !visitor(row) {
                    return false;
                }
            }
        }
        true
    }

    /// Every block but the last holds exactly `BLOCK_ROWS` rows; a short block
    /// is terminal and seals the cache, so ordinal division addresses it.
    pub(crate) fn get(&self, ordinal: usize) -> Option<&T> {
        self.blocks
            .get(ordinal / BLOCK_ROWS)?
            .rows
            .get(ordinal % BLOCK_ROWS)
    }

    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    /// Requested owned capacity, including the directory and all nested heaps.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn budget(&self) -> usize {
        self.budget.limit
    }

    pub(crate) fn total_rows(&self) -> usize {
        self.total_rows
    }
}

impl<T> Drop for RowCache<T> {
    fn drop(&mut self) {
        drop(core::mem::take(&mut self.blocks));
        self.budget.release(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Row {
        id: usize,
        heap: Vec<u8>,
    }

    impl HeapBytes for Row {
        fn heap_bytes(&self) -> usize {
            self.heap.capacity()
        }
    }

    fn owned_bytes(cache: &RowCache<Row>) -> usize {
        cache.blocks.capacity() * core::mem::size_of::<Block<Row>>()
            + cache
                .blocks
                .iter()
                .map(|block| {
                    block.rows.capacity() * core::mem::size_of::<Row>()
                        + block
                            .rows
                            .iter()
                            .map(|row| row.heap.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    fn identities(cache: &RowCache<Row>) -> Vec<usize> {
        let mut ids = Vec::new();
        assert!(cache.try_visit(&mut |row| {
            ids.push(row.id);
            true
        }));
        ids
    }

    #[test]
    fn nested_capacities_stay_bounded_across_block_boundaries() {
        for budget in [
            0, 1, 23, 24, 63, 64, 95, 96, 127, 128, 255, 511, 1024, 4096, 32768,
        ] {
            let mut cache = RowCache::new(budget, 65);
            for id in 0..65 {
                cache.push(Row {
                    id,
                    heap: Vec::with_capacity(id % 7 * 19),
                });
                assert_eq!(cache.bytes(), owned_bytes(&cache));
                assert!(cache.bytes() <= budget);
            }
            assert_eq!(identities(&cache), (0..cache.len()).collect::<Vec<_>>());
        }
    }

    #[test]
    fn oversized_record_seals_the_prefix_before_later_smaller_records() {
        let mut cache = RowCache::new(4096, 1000);
        for id in 0..3 {
            cache.push(Row {
                id,
                heap: Vec::with_capacity(17),
            });
        }
        cache.push(Row {
            id: 3,
            heap: Vec::with_capacity(4096),
        });
        for id in 4..65 {
            cache.push(Row {
                id,
                heap: Vec::new(),
            });
        }
        assert_eq!(identities(&cache), [0, 1, 2]);
        assert_eq!(cache.bytes(), owned_bytes(&cache));
        assert!(cache.bytes() <= 4096);
    }

    #[test]
    fn simultaneous_caches_share_the_allowance_and_release_it_on_drop() {
        let budget = Arc::new(DerivativeBudget::new(8192));
        let mut first = RowCache::with_budget(Arc::clone(&budget), 65);
        let mut second = RowCache::with_budget(Arc::clone(&budget), 65);
        for id in 0..65 {
            first.push(Row {
                id,
                heap: Vec::with_capacity(73),
            });
            second.push(Row {
                id,
                heap: Vec::with_capacity(113),
            });
            assert_eq!(
                budget.used.load(Ordering::Relaxed),
                first.bytes() + second.bytes()
            );
            assert!(first.bytes() + second.bytes() <= 8192);
        }
        for ordinal in 0..first.len() {
            assert_eq!(first.get(ordinal).map(|row| row.id), Some(ordinal));
        }
        assert!(first.get(first.len()).is_none());
        let first_bytes = first.bytes();
        let available = budget.remaining();
        drop(first);
        assert_eq!(budget.remaining(), available + first_bytes);
        let mut replacement = RowCache::with_budget(Arc::clone(&budget), 65);
        replacement.push(Row {
            id: 0,
            heap: Vec::with_capacity(31),
        });
        assert_eq!(replacement.len(), 1);
        assert!(replacement.bytes() + second.bytes() <= 8192);
        drop(replacement);
        drop(second);
        assert_eq!(budget.remaining(), 8192);
    }

    #[test]
    fn released_quota_never_appends_past_a_short_block() {
        let limit = 8192;
        let budget = Arc::new(DerivativeBudget::new(limit));
        // Both directories are admitted while the allowance is whole, so the
        // short cache keeps room for several blocks.
        let mut short = RowCache::with_budget(Arc::clone(&budget), 65);
        let mut hog = RowCache::with_budget(Arc::clone(&budget), 65);
        hog.push(Row {
            id: 0,
            heap: Vec::with_capacity(6500),
        });
        // Only a short first block fits now; `short` admits its first row there.
        short.push(Row {
            id: 0,
            heap: Vec::new(),
        });
        assert!(budget.remaining() < BLOCK_ROWS * core::mem::size_of::<Row>());
        assert_eq!(
            budget.used.load(Ordering::Relaxed),
            short.bytes() + hog.bytes()
        );
        drop(hog);
        assert_eq!(budget.remaining(), limit - short.bytes());
        assert!(budget.remaining() >= BLOCK_ROWS * core::mem::size_of::<Row>());
        for id in 1..short.total_rows() {
            short.push(Row {
                id,
                heap: Vec::new(),
            });
            assert_eq!(short.bytes(), owned_bytes(&short));
            assert!(short.bytes() <= limit);
        }
        let len = short.len();
        // The short block stays terminal: the cache seals there instead of
        // appending a block that `get` cannot address.
        assert!(len < short.total_rows());
        assert_eq!(identities(&short), (0..len).collect::<Vec<_>>());
        for ordinal in 0..len {
            assert_eq!(short.get(ordinal).map(|row| row.id), Some(ordinal));
        }
        assert!(short.get(len).is_none());
        drop(short);
        assert_eq!(budget.remaining(), limit);
    }
}
