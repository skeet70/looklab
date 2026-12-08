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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureUnusableReason {
    StartingStateOutsidePinnedLookDomain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotFittedReason {
    NoUsableCapture,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartingNuisances {
    pub exposure: f64,
    pub wb_log_r: f64,
    pub wb_log_b: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureEligibility {
    pub image: usize,
    pub offered: usize,
    pub used: usize,
    pub excluded: SampleExclusion,
    pub unusable: Option<CaptureUnusableReason>,
    pub starting_nuisances: StartingNuisances,
}
