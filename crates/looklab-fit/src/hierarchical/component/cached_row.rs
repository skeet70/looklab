// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{JointRow, RowCurvature};
use crate::row_cache::HeapBytes;

pub(super) struct CachedRow {
    pub(super) row: JointRow,
    pub(super) curvature: Option<RowCurvature>,
}

impl HeapBytes for CachedRow {
    fn heap_bytes(&self) -> usize {
        self.row.heap_bytes()
            + self.curvature.as_ref().map_or(0, |curvature| {
                curvature.curvature.heap_bytes()
                    + (curvature.raw_to_joint.capacity()
                        + curvature.firmware_raw.capacity()
                        + curvature.negated_raw.capacity())
                        * core::mem::size_of::<(u32, u32)>()
            })
    }
}
