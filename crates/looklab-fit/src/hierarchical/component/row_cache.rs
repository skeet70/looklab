// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{JointRow, RowCurvature};

const BLOCK_ROWS: usize = 32;

pub(super) struct CachedRow {
    pub(super) row: JointRow,
    pub(super) curvature: Option<RowCurvature>,
}

impl CachedRow {
    fn heap_bytes(&self) -> usize {
        self.row.heap_bytes()
            + self.curvature.as_ref().map_or(0, |curvature| {
                curvature.curvature.heap_bytes()
                    + (curvature.raw_to_joint.capacity() + curvature.firmware_raw.capacity())
                        * core::mem::size_of::<(u32, u32)>()
            })
    }
}

struct Block {
    rows: Vec<CachedRow>,
}

/// A canonical prefix shared by every family in one frozen component state.
pub(super) struct RowCache {
    blocks: Vec<Block>,
    budget: usize,
    bytes: usize,
    rows: usize,
    total_rows: usize,
    sealed: bool,
}

impl RowCache {
    pub(super) fn new(budget: usize, total_rows: usize) -> Self {
        let maximum_rows = total_rows.min(budget / core::mem::size_of::<CachedRow>());
        let maximum_blocks = maximum_rows.div_ceil(BLOCK_ROWS);
        let blocks = Vec::with_capacity(maximum_blocks);
        let bytes = blocks.capacity() * core::mem::size_of::<Block>();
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

    pub(super) fn push(&mut self, row: JointRow, curvature: Option<RowCurvature>) {
        if self.sealed {
            return;
        }
        let row = CachedRow { row, curvature };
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
                .min(remaining / core::mem::size_of::<CachedRow>());
            if capacity == 0 {
                self.sealed = true;
                return;
            }
            let rows = Vec::with_capacity(capacity);
            let allocation = rows.capacity() * core::mem::size_of::<CachedRow>();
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

    pub(super) fn try_visit(&self, visitor: &mut dyn FnMut(&CachedRow) -> bool) -> bool {
        for block in &self.blocks {
            for row in &block.rows {
                if !visitor(row) {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn len(&self) -> usize {
        self.rows
    }

    /// Requested owned capacity, including the block directory and all nested row heaps.
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn wants_more(&self) -> bool {
        !self.sealed && self.rows < self.total_rows
    }

    pub(super) fn budget(&self) -> usize {
        self.budget
    }

    pub(super) fn total_rows(&self) -> usize {
        self.total_rows
    }
}
