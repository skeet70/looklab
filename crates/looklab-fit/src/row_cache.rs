// SPDX-License-Identifier: AGPL-3.0-or-later

pub(crate) const DERIVATIVE_CACHE_BYTES: usize = 256 * 1024 * 1024;
const BLOCK_ROWS: usize = 32;

/// Owned heap capacities beyond the inline record, excluding allocator overhead.
pub(crate) trait HeapBytes {
    fn heap_bytes(&self) -> usize;
}

struct Block<T> {
    rows: Vec<T>,
}

/// Consumers retain this prefix and regenerate only its suffix.
pub(crate) struct RowCache<T> {
    blocks: Vec<Block<T>>,
    budget: usize,
    bytes: usize,
    rows: usize,
    total_rows: usize,
    sealed: bool,
}

impl<T: HeapBytes> RowCache<T> {
    pub(crate) fn new(budget: usize, total_rows: usize) -> Self {
        assert!(core::mem::size_of::<T>() > 0, "cache records must have storage");
        let maximum_rows = total_rows.min(budget / core::mem::size_of::<T>());
        let maximum_blocks = maximum_rows.div_ceil(BLOCK_ROWS);
        let blocks = Vec::with_capacity(maximum_blocks);
        let bytes = blocks.capacity() * core::mem::size_of::<Block<T>>();
        if bytes > budget {
            return Self {
                blocks: Vec::new(),
                budget,
                bytes: 0,
                rows: 0,
                total_rows,
                sealed: true,
            };
        }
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
        let Some(remaining) = self
            .budget
            .checked_sub(self.bytes)
            .and_then(|value| value.checked_sub(heap))
        else {
            self.sealed = true;
            return;
        };
        let full = self
            .blocks
            .last()
            .is_none_or(|block| block.rows.len() == block.rows.capacity());
        if full {
            if self.blocks.len() == self.blocks.capacity() {
                self.sealed = true;
                return;
            }
            let capacity = BLOCK_ROWS
                .min(self.total_rows - self.rows)
                .min(remaining / core::mem::size_of::<T>());
            if capacity == 0 {
                self.sealed = true;
                return;
            }
            let rows = Vec::with_capacity(capacity);
            let allocation = rows.capacity() * core::mem::size_of::<T>();
            if allocation > remaining {
                self.sealed = true;
                return;
            }
            self.bytes += allocation;
            self.blocks.push(Block { rows });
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

    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    /// Requested owned capacity, including the directory and all nested heaps.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn budget(&self) -> usize {
        self.budget
    }

    pub(crate) fn total_rows(&self) -> usize {
        self.total_rows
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
                        + block.rows.iter().map(|row| row.heap.capacity()).sum::<usize>()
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
        for budget in [0, 1, 23, 24, 63, 64, 95, 96, 127, 128, 255, 511, 1024, 4096, 32768] {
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
}
