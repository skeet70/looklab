// SPDX-License-Identifier: AGPL-3.0-or-later

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleExclusionReason {
    PinnedLookDomain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleExclusion {
    pub reason: SampleExclusionReason,
    pub samples: usize,
}

impl SampleExclusion {
    pub fn pinned_look_domain(samples: usize) -> Vec<Self> {
        if samples == 0 {
            Vec::new()
        } else {
            vec![Self {
                reason: SampleExclusionReason::PinnedLookDomain,
                samples,
            }]
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitSampleCounts {
    pub used: usize,
    pub excluded: SampleExclusion,
}

impl FitSampleCounts {
    pub const fn pinned_look_domain(used: usize, excluded: usize) -> Self {
        Self {
            used,
            excluded: SampleExclusion {
                reason: SampleExclusionReason::PinnedLookDomain,
                samples: excluded,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitSampleNotice {
    pub fit: crate::BodyRealizationVersionId,
    pub counts: FitSampleCounts,
}
