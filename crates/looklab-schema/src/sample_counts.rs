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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinnedFitScope {
    Realization,
    Recipe,
    ExperimentalCalibration,
}

impl PinnedFitScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Realization => "realization",
            Self::Recipe => "recipe",
            Self::ExperimentalCalibration => "experimental_calibration",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedCaptureNotice {
    pub subject: crate::BodyRealizationId,
    pub target: crate::FamilyTargetId,
    pub scope: PinnedFitScope,
    pub fit_digest: crate::Sha256Hex,
    pub waiting: Option<NotFittedReason>,
    pub completed: bool,
    pub published_revision: Option<crate::RealizationRevisionId>,
    pub complementary_waiting: Option<NotFittedReason>,
    pub complementary_published_revision: Option<crate::RealizationRevisionId>,
    pub contribution: crate::ContributionRef,
    pub image: crate::ImageRef,
    pub eligibility: CaptureEligibility,
}

impl PinnedCaptureNotice {
    pub fn used_while_other_stage_waits(&self) -> bool {
        self.published_revision.is_some()
            && self.complementary_waiting.is_some()
            && self.eligibility.used > 0
    }
}
