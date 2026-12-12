// SPDX-License-Identifier: AGPL-3.0-or-later
//! Global hierarchical fit across bodies (docs/02 §4.3): block coordinate descent
//! between body/realization parameters and the shared family target, then a recipe
//! stage with the family target frozen.

use std::collections::{BTreeMap, BTreeSet};

use looklab_body::{
    A0Source, AnchorOptions, Delta6, InputTransform, TransformVersion, chart_anchor_terms,
};
use looklab_color::{Mat3, RgbSpace};
use looklab_model::basis::{S_COEFS, TONE_COEFS, VOLUME_COEFS};
use looklab_model::domain_penalty::{DOMAIN_AXES, PenaltyDerivatives};
use looklab_model::output::REFERENCE_CLIP_K;
use looklab_model::realization::{ControlResponseModel, Delta, ResponseComponent};
use looklab_model::{Look, Tone};
use looklab_schema::{
    BodyId, BodyRealizationId, ControlEpochId, FamilyTargetId, FirmwareVersion, JointNoProposal,
    LookId, NumericalBlock, NumericalFailure,
};

use crate::fit;
use crate::gauge::{ComponentGauge, WbModeClass};
use crate::layout::{Bound, CLIP_K_MAX, CLIP_K_MIN, Layout, Params};
use crate::observation::SigmaSample;
use crate::predict::{ColumnMap, ImageCtx, Jac, ResponseTerm, evaluate_sample};
use crate::problem::{Problem, RowModel, Sample};
use crate::solve::{factor_in_place, solve_in_place};
use crate::types::{
    CertificateOrigin, CertificateTermination, CertificateWork, ContributorId, Density,
    ExposureModeId, ExposureOffset, FinalStageState, FitError, FitImage, FitOptions, FitStage,
    ImageIntent, ImageNuisances, Nats, PreviousSupport, ProbeUncertainty, Result, SampleExclusion,
    StageLambdas, StationarityBounds, StationarityCertificate, StationarityReport, WarmStartBlock,
};

pub(crate) mod component;
mod conditional_firmware;
pub use conditional_firmware::{
    ConditionalFirmwareCovariance, FirmwareCovarianceCoordinate, FirmwareEstimateStatus,
    HeldoutDifferential, LocalFirmwareEligibility, LocalFirmwareEntry, LocalFirmwareReport,
    LocalFirmwareScope, PrecisionStatus, UpstreamIndependence, eligible_local_firmware,
};
use conditional_firmware::{FirmwareDataRow, FirmwareDataSink, LocalFirmwareState};
mod concurrency;
#[cfg(all(test, feature = "synth"))]
mod control_response_tests;
#[cfg(all(test, feature = "synth"))]
mod family_arm_tests;
mod native_endpoint;
mod native_stage;
#[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
pub mod replay;
mod scoped;
pub use concurrency::FitThreads;
pub use native_endpoint::{
    NativeEndpoint, NativeEndpointFamilyClip, NativeEndpointResidualMask, certify_native_endpoint,
};
use native_stage::{FamilyPublication, NativeFamily, RecipeStart};
pub use native_stage::{
    NativeStageDigest, NativeStageMemo, fit_hierarchical_from_native_stage, native_stage_digest,
};
pub use scoped::{
    CalibrationCoordinate, CalibrationJointCovariance, CalibrationPin, CaptureAxis,
    CaptureOriginSet, CheckpointProgress, DeltaAxis, FamilyNativeEndpoint, FamilyNativeFit,
    NativeAttempt, NativeCalibration, NotFitted, RealizationEligibility, RecipeFit, RecipeHold,
    RecipeModeOffset, RecipeRealizationFit, WbAxis, experimental_checkpoint_eligibility,
    fit_calibration_release, fit_experimental_body_calibration, fit_family_recipe,
    fit_family_update,
};

/// Two firmware offset coordinates: a constant `T` shift and a constant `log G` shift.
pub const FIRMWARE_PARAMETERS: usize = 2;

const RESPONSE_PRIOR_PRECISION: f64 = 10.0;
// The body certificate encloses a positive quadratic model, not the nonlinear objective.
const CONDITIONAL_POLISH_NATS: f64 = 1e-4;
/// Absolute change in certificate upper nats over two consecutive plateaued body sweeps.
const CONDITIONAL_PLATEAU_NATS: f64 = 1e-8;

/// Globally consistent firmware identity: body, resolved control epoch and normalized version.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FirmwareId {
    pub body: BodyId,
    pub epoch: ControlEpochId,
    pub version: FirmwareVersion,
}

impl FirmwareId {
    /// # Errors
    /// An invalid firmware version string.
    pub fn new(body: BodyId, epoch: ControlEpochId, version: &str) -> Result<Self> {
        let version = version
            .parse::<FirmwareVersion>()
            .map_err(|error| FitError::Firmware(error.to_string()))?;
        Ok(Self {
            body,
            epoch,
            version,
        })
    }
}

#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FamilyFirmwareId {
    pub family: LookId,
    pub realization: BodyRealizationId,
    pub firmware: FirmwareId,
}

/// One observed firmware version of a realization as the fit leaves it (docs/02 §4.2).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FirmwareArm {
    /// The realization's structural reference, at offset zero.
    Reference,
    /// A free arm under the firmware prior, with what the training data resolved.
    Estimated {
        offset: [f64; FIRMWARE_PARAMETERS],
        evidence: looklab_schema::FirmwareEvidence,
    },
    /// Observed without a value.
    NotEstimated(looklab_schema::NotEstimatedReason),
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct HierImage {
    pub image: FitImage,
    pub firmware: FirmwareId,
    pub wb_mode: WbModeClass,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct ReservedRealization {
    pub realization: BodyRealizationId,
    pub units: BTreeSet<crate::HoldoutGroupId>,
    pub images: Vec<HierImage>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BodyWarmStart {
    pub delta: Delta6,
    pub exposure: Vec<ExposureOffset>,
    pub wb: Vec<(WbModeClass, [f64; 2])>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RealizationWarmStart {
    pub clip_k: f64,
    pub nuisances: Vec<ImageNuisances>,
    /// LM damping at the saved state.
    pub damping: f64,
    #[serde(default)]
    pub response: Option<ControlResponseModel>,
    #[serde(default)]
    pub coefficients: Vec<f64>,
}

/// A native image's contribution to the exposure constraint at its family pin.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PinnedNativeExposure {
    pub target: FamilyTargetId,
    pub realization: BodyRealizationId,
    pub image_index: usize,
    pub weight: f64,
    pub exposure: f64,
}

impl PinnedNativeExposure {
    /// Bind a member whose captures do not occur in the family's other realizations.
    pub fn for_member(
        realization: &RealizationData,
        state: &RealizationWarmStart,
    ) -> Result<Vec<Self>> {
        if realization.images.len() != state.nuisances.len() {
            return Err(FitError::Hierarchy(
                "pinned exposure row count differs".into(),
            ));
        }
        let entries: Vec<_> = realization
            .images
            .iter()
            .zip(&state.nuisances)
            .enumerate()
            .filter(|(_, (tag, _))| tag.image.intent == ImageIntent::Native)
            .collect();
        let weights =
            fit::capture_weights(entries.iter().map(|(_, (tag, _))| tag.image.capture_key()));
        Ok(entries
            .into_iter()
            .zip(weights)
            .map(|((image_index, (_, nuisance)), weight)| Self {
                target: realization.target.clone(),
                realization: realization.id.clone(),
                image_index,
                weight,
                exposure: nuisance.exposure,
            })
            .collect())
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct RealizationData {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub model: Option<ControlResponseModel>,
    pub images: Vec<HierImage>,
    pub warm: Option<RealizationWarmStart>,
}

impl RealizationData {
    fn firmware_key(&self, firmware: &FirmwareId) -> FamilyFirmwareId {
        FamilyFirmwareId {
            family: self.target.family.clone(),
            realization: self.id.clone(),
            firmware: firmware.clone(),
        }
    }

    fn firmware_reference(&self, options: &HierOptions) -> Option<FirmwareId> {
        if let Some(reference) = options.firmware_references.get(&self.id) {
            return Some(reference.clone());
        }
        let mut counts = FirmwareCaptureCounts::default();
        counts.add(&self.images);
        counts.reference()
    }
}

#[derive(Default)]
struct FirmwareCaptureCounts<'a>(
    BTreeMap<&'a FirmwareId, (BTreeSet<crate::types::CaptureKey>, usize)>,
);

impl<'a> FirmwareCaptureCounts<'a> {
    fn add(&mut self, images: &'a [HierImage]) {
        for tag in images
            .iter()
            .filter(|tag| tag.image.intent == ImageIntent::Native)
        {
            let (captures, anonymous) = self.0.entry(&tag.firmware).or_default();
            if let Some(key) = tag.image.capture_key() {
                captures.insert(key);
            } else {
                *anonymous += 1;
            }
        }
    }

    fn reference(self) -> Option<FirmwareId> {
        self.0
            .into_iter()
            .max_by(
                |(left, (captures_left, anonymous_left)),
                 (right, (captures_right, anonymous_right))| {
                    (captures_left.len() + anonymous_left)
                        .cmp(&(captures_right.len() + anonymous_right))
                        .then_with(|| right.cmp(left))
                },
            )
            .map(|(id, _)| id.clone())
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct BodyData {
    pub id: BodyId,
    pub transform: InputTransform,
    pub default_mode: ExposureModeId,
    pub default_wb_mode: WbModeClass,
    pub charts: Vec<looklab_body::ChartSession>,
    pub warm: Option<BodyWarmStart>,
    pub realizations: Vec<RealizationData>,
}

impl BodyData {
    fn nominal_mode_offset(&self, mode: ExposureModeId) -> f64 {
        self.realizations
            .iter()
            .flat_map(|realization| &realization.images)
            .find(|tag| tag.image.exposure_mode == mode)
            .map_or(0.0, |tag| tag.image.nominal_mode_offset.ev())
    }

    /// Chart- and SSF-sourced priors are tight enough to define the global `Δ` gauge.
    pub fn anchored(&self) -> bool {
        matches!(self.transform.source(), A0Source::Ssf | A0Source::Chart)
    }

    fn native_samples(&self, options: &FitOptions) -> usize {
        self.realizations
            .iter()
            .flat_map(|realization| realization.images.iter())
            .filter(|tag| scoped::has_native_mass(tag, options))
            .map(|image| image.image.samples.n())
            .sum()
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub enum FamilyMode {
    Fit,
    Pinned(Box<Look>),
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct FamilyData {
    pub target: FamilyTargetId,
    pub mode: FamilyMode,
    pub previous_support: Option<PreviousSupport>,
}

impl FamilyData {
    pub fn pinned(target: FamilyTargetId, look: Look) -> Self {
        Self {
            target,
            mode: FamilyMode::Pinned(Box::new(look)),
            previous_support: None,
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct HierInput {
    pub families: Vec<FamilyData>,
    pub bodies: Vec<BodyData>,
}

fn bind_firmware_references(input: &HierInput, options: &mut HierOptions) -> Result<()> {
    options.firmware_references =
        resolved_firmware_references(input, &options.firmware_references)?;
    Ok(())
}

fn resolved_firmware_references(
    input: &HierInput,
    supplied: &BTreeMap<BodyRealizationId, FirmwareId>,
) -> Result<BTreeMap<BodyRealizationId, FirmwareId>> {
    let mut references = BTreeMap::new();
    let mut counts = BTreeMap::<&BodyRealizationId, FirmwareCaptureCounts<'_>>::new();
    for realization in input.bodies.iter().flat_map(|body| &body.realizations) {
        if let Some(reference) = supplied.get(&realization.id) {
            if reference.body != realization.id.body || reference.epoch != realization.id.epoch {
                return Err(FitError::Hierarchy(format!(
                    "firmware reference does not match realization {:?}",
                    realization.id
                )));
            }
            references.insert(realization.id.clone(), reference.clone());
            continue;
        }
        counts
            .entry(&realization.id)
            .or_default()
            .add(&realization.images);
    }
    for (subject, versions) in counts {
        if let Some(id) = versions.reference() {
            references.insert(subject.clone(), id);
        }
    }
    Ok(references)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HierStateGeneration(pub u32);

impl HierStateGeneration {
    /// Square-root inclusion row weights in the objective (docs/02 §4.1).
    pub const CURRENT: Self = Self(16);
    /// Whether a fit can resume from a state of this generation.
    pub fn resumable(self) -> bool {
        self == Self::CURRENT
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HierFingerprint(pub u64);

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BodyResume {
    pub id: BodyId,
    pub state: BodyWarmStart,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RealizationResume {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub state: RealizationWarmStart,
    #[serde(default)]
    pub recipe_fitted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_look_exclusions: Vec<Option<PinnedLookEligibility>>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PinnedLookEligibility {
    rows: Vec<usize>,
    record: looklab_schema::CaptureEligibility,
}

const UNUSABLE_CAPTURE_EXCLUDED_DENOMINATOR: usize = 2;

impl PinnedLookEligibility {
    fn new(
        image: usize,
        offered: usize,
        rows: Vec<usize>,
        retained_mass: bool,
        nuisance: [f64; 3],
    ) -> Self {
        use looklab_schema::{CaptureEligibility, CaptureUnusableReason, StartingNuisances};
        let excluded = rows.len();
        let unusable = (excluded > offered / UNUSABLE_CAPTURE_EXCLUDED_DENOMINATOR)
            .then_some(CaptureUnusableReason::StartingStateOutsidePinnedLookDomain);
        Self {
            rows,
            record: CaptureEligibility {
                image,
                offered,
                used: if unusable.is_some() || !retained_mass {
                    0
                } else {
                    offered - excluded
                },
                excluded: looklab_schema::FitSampleCounts::pinned_look_domain(0, excluded).excluded,
                unusable,
                starting_nuisances: StartingNuisances {
                    exposure: nuisance[0],
                    wb_log_r: nuisance[1],
                    wb_log_b: nuisance[2],
                },
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FamilyResume {
    pub target: FamilyTargetId,
    pub theta: Vec<f64>,
    pub lambdas: StageLambdas,
    /// Final-refinement state of the conditional Look solve, carried only when it certified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_state: Option<FinalStageState>,
}

/// Subject-bound hierarchical solver state for resuming an unfinished solve.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HierState {
    pub generation: HierStateGeneration,
    pub fingerprint: HierFingerprint,
    pub outer_iterations: usize,
    pub bodies: Vec<BodyResume>,
    pub realizations: Vec<RealizationResume>,
    #[serde(default)]
    pub published_bodies: Vec<BodyResume>,
    #[serde(default)]
    pub published_realizations: Vec<RealizationResume>,
    pub families: Vec<FamilyResume>,
    pub firmware: Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    /// Contributor noise scale per id.
    pub sigma: Vec<(ContributorId, f64)>,
    pub body_decrement: Option<f64>,
    pub families_certified: bool,
    /// Step-model state of each component's joint refinement, by component index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joint: Vec<FinalStageState>,
    pub converged: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum BodyPin {
    /// Shared body Δ/ξ/ω are free coordinates of the conditional objective.
    Free,
    /// Shared body Δ/ξ/ω are fixed at the authoritative native-stage states.
    Native(Vec<BodyResume>),
    /// Shared body Δ/ξ/ω are fixed at the authoritative published states.
    Published(Vec<BodyResume>),
}

impl BodyPin {
    pub fn fixed(&self) -> bool {
        !matches!(self, Self::Free)
    }

    fn resumes(&self) -> Option<&[BodyResume]> {
        match self {
            Self::Free => None,
            Self::Native(resumes) | Self::Published(resumes) => Some(resumes),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct HierOptions {
    pub fit: FitOptions,
    pub outer_iterations: usize,
    pub body_iterations: usize,
    pub firmware_prior_sd: [f64; FIRMWARE_PARAMETERS],
    pub anchor: AnchorOptions,
    /// Persisted component gauges; a designated body in the member set is kept.
    pub gauges: Vec<ComponentGauge>,
    /// Persisted component membership for exact gauge reuse and missing-gauge detection.
    pub gauge_scopes: Vec<GaugeScope>,
    /// Fixed firmware offsets used by pinned-family fits.
    pub firmware: Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    #[cfg_attr(feature = "replay", serde(default, with = "firmware_reference_serde"))]
    pub firmware_references: BTreeMap<BodyRealizationId, FirmwareId>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub local_firmware: BTreeSet<LocalFirmwareScope>,
    /// Component-native log noise scales, keyed by the conditional input's contributor IDs.
    #[cfg_attr(feature = "replay", serde(default))]
    pub pinned_sigma: BTreeMap<ContributorId, f64>,
    /// Family regularization selected at each immutable family pin.
    #[cfg_attr(feature = "replay", serde(default))]
    pub pinned_lambdas: BTreeMap<FamilyTargetId, StageLambdas>,
    /// Native-set exposure contributions at the immutable family pins, in input image order.
    #[cfg_attr(feature = "replay", serde(default))]
    pub pinned_native_exposures: Vec<PinnedNativeExposure>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub native_recipe_fallbacks: Vec<NativeRecipeFallback>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub pinned_captures: Vec<crate::CaptureNuisance>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub pinned_origin_sd: Option<looklab_model::file::ExposureOriginSd>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub capture_gauges: Vec<crate::CaptureGauge>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub reserved_holdouts: Vec<ReservedRealization>,
    /// Whether shared body Δ/ξ/ω are free or fixed at an authoritative body-stage state.
    pub body_pin: BodyPin,
    pub resume: Option<HierState>,
    /// Does not affect results.
    pub threads: FitThreads,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeRecipeFallback {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub state: RealizationWarmStart,
}

impl Default for HierOptions {
    fn default() -> Self {
        Self {
            fit: FitOptions::default(),
            outer_iterations: 3,
            body_iterations: 6,
            firmware_prior_sd: [0.5, 0.03],
            anchor: AnchorOptions::default(),
            gauges: Vec::new(),
            gauge_scopes: Vec::new(),
            firmware: Vec::new(),
            firmware_references: BTreeMap::new(),
            local_firmware: BTreeSet::new(),
            pinned_sigma: BTreeMap::new(),
            pinned_lambdas: BTreeMap::new(),
            pinned_native_exposures: Vec::new(),
            native_recipe_fallbacks: Vec::new(),
            pinned_captures: Vec::new(),
            pinned_origin_sd: None,
            reserved_holdouts: Vec::new(),
            capture_gauges: Vec::new(),
            body_pin: BodyPin::Free,
            resume: None,
            threads: FitThreads::default(),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct BodyParameters {
    pub id: BodyId,
    /// Fitted `Δ` with its covariance. Historical hierarchical fits carry the source prior.
    pub transform: InputTransform,
    pub exposure: Vec<ExposureOffset>,
    pub wb: Vec<(WbModeClass, [f64; 2])>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RealizationCaptureNuisance {
    pub id: crate::CaptureId,
    pub exposure: f64,
    pub wb_log_r: f64,
    pub wb_log_b: f64,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct RealizationParameters {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub firmware_reference: Option<FirmwareId>,
    /// Fitted realization clip; distinct from the family's nominal rendering clip.
    pub clip_k: f64,
    pub images: Vec<ImageNuisances>,
    pub captures: Vec<RealizationCaptureNuisance>,
    pub model: Option<ControlResponseModel>,
    pub response_covariance: Option<looklab_model::file::ResponseCovarianceEstimate>,
    pub recipe_fitted: bool,
    pub native_sample_counts: looklab_schema::FitSampleCounts,
    pub sample_counts: looklab_schema::FitSampleCounts,
    pub capture_eligibility: Vec<looklab_schema::CaptureEligibility>,
    pub not_fitted: Option<looklab_schema::NotFittedReason>,
    pub native_not_fitted: Option<looklab_schema::NotFittedReason>,
    /// LM damping at the returned state, for subject-bound resume.
    pub damping: f64,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct LookProvenance {
    pub body: BodyId,
    pub realization: BodyRealizationId,
    pub target: FamilyTargetId,
    pub transform_version: TransformVersion,
    pub delta: Delta6,
    pub exposure: Vec<ExposureOffset>,
    pub wb: Vec<(WbModeClass, [f64; 2])>,
    pub clip_k: f64,
    pub model_version: Option<u32>,
}

/// Image indices of one body inside a pooled family fit.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct BodyGroup {
    pub body: BodyId,
    pub images: Vec<usize>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct FamilyParameters {
    pub target: FamilyTargetId,
    pub look: Look,
    pub firmware: Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    pub probes: ProbeUncertainty,
    pub probe_covariance_absence: Option<ProbeCovarianceAbsence>,
    pub density: Density,
    /// Nominal canonical rendering clip, not a realization's fitted `k`.
    pub clip_k: f64,
    /// Output encoding of the post-clip probe predictions.
    pub output_space: RgbSpace,
    pub provenance: Vec<LookProvenance>,
    /// Native images with the native-stage body/realization parameters the family was fitted against.
    pub pool: Vec<FitImage>,
    pub groups: Vec<BodyGroup>,
    /// Full conditional solver state, for subject-bound resume.
    pub theta: Vec<f64>,
    pub lambdas: StageLambdas,
    pub held_out: HeldOutEvidence,
    pub holdout_measurements: HoldoutMeasurements,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ProbeCovarianceAbsence {
    MultiFamilyComponent,
    UncertifiedEndpoint,
    HistoricalCertification,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum HierLimitation {
    NotConverged,
    NoFamilyCertificate,
    FamilyNotStationary,
    /// The active body block has no validated interval certificate.
    BodyCertificateUnavailable,
    /// The final body block certificate is not certified stationary.
    BodyNotStationary,
    /// The finalized native body snapshot certificate is not certified stationary.
    NativeBodyNotStationary,
    RecipeStageInfeasible,
    /// Family probe uncertainty uses the nominal target clip, not each realization's fitted k.
    NominalClipForProbeUncertainty,
    /// A family's held-out model-error refit did not converge; its probes carry no held-out evidence.
    HeldOutRefitFailed,
    /// The native body certificate is stationary but polishing stopped on a plateau.
    PolishPlateau {
        upper: Nats,
        iteration: usize,
    },
    /// Native polishing froze without a stationarity certificate.
    PlateauAboveTolerance {
        upper: Nats,
        iteration: usize,
    },
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct HierDiagnostics {
    pub evaluations: usize,
    pub outer_iterations: usize,
    pub sigma_v: Vec<(ContributorId, f64)>,
    pub converged: bool,
    pub family_certificate: Option<StationarityReport>,
    pub body_certificate: Option<StationarityReport>,
    pub native_body_certificate: Option<StationarityReport>,
    pub body_decrement: Option<f64>,
    pub limitations: Vec<HierLimitation>,
    #[cfg_attr(feature = "replay", serde(skip_serializing_if = "Vec::is_empty"))]
    pub sample_exclusions: Vec<SampleExclusion>,
    pub not_fitted: Option<looklab_schema::NotFittedReason>,
    pub native_not_fitted: Option<looklab_schema::NotFittedReason>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct HierarchicalFit {
    pub families: Vec<FamilyParameters>,
    pub bodies: Vec<BodyParameters>,
    pub realizations: Vec<RealizationParameters>,
    pub captures: Vec<crate::CaptureNuisance>,
    pub components: Vec<ComponentGauge>,
    pub diagnostics: HierDiagnostics,
    pub state: HierState,
    /// Every natively observed firmware version of each family realization.
    pub firmware_arms: Vec<(FamilyFirmwareId, FirmwareArm)>,
    /// Log noise scales profiled from the component's native likelihood rows.
    #[cfg_attr(feature = "replay", serde(skip_serializing_if = "BTreeMap::is_empty"))]
    pub estimated_noise: BTreeMap<ContributorId, f64>,
    #[cfg_attr(feature = "replay", serde(skip))]
    pub native_stage: Option<NativeStageMemo>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct PinnedFamily {
    pub target: FamilyTargetId,
    pub look: Look,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct GaugeBinding {
    pub gauge: ComponentGauge,
    /// `true` only when the binding came from `HierOptions::gauges`.
    pub persisted: bool,
}

/// Persisted gauge plus the bodies of the component it was established for.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GaugeScope {
    pub gauge: ComponentGauge,
    pub bodies: Vec<BodyId>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize))]
pub struct RealizationFit {
    pub families: Vec<PinnedFamily>,
    pub bodies: Vec<BodyParameters>,
    pub realizations: Vec<RealizationParameters>,
    pub captures: Vec<crate::CaptureNuisance>,
    pub gauges: Vec<GaugeBinding>,
    pub diagnostics: HierDiagnostics,
    pub state: HierState,
    pub profiled_sigma: BTreeMap<ContributorId, f64>,
    pub published_profiled_sigma: Option<BTreeMap<ContributorId, f64>>,
    pub local_firmware: Vec<LocalFirmwareReport>,
}

impl HierarchicalFit {
    /// Every family whose native body set intersects `dirty`.
    pub fn refit_cascade(&self, dirty: &[BodyId]) -> Vec<FamilyTargetId> {
        let dirty: std::collections::HashSet<&str> =
            dirty.iter().map(|body| body.as_str()).collect();
        let mut out: Vec<FamilyTargetId> = self
            .families
            .iter()
            .filter(|family| {
                family
                    .provenance
                    .iter()
                    .any(|entry| dirty.contains(entry.body.as_str()))
            })
            .map(|family| family.target.clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Realization subjects whose body intersects `dirty`.
    pub fn affected_realizations(
        &self,
        dirty: &[BodyId],
    ) -> Vec<(BodyRealizationId, FamilyTargetId)> {
        let dirty: std::collections::HashSet<&str> =
            dirty.iter().map(|body| body.as_str()).collect();
        self.realizations
            .iter()
            .filter(|realization| dirty.contains(realization.id.body.as_str()))
            .map(|realization| (realization.id.clone(), realization.target.clone()))
            .collect()
    }

    pub fn family(&self, target: &FamilyTargetId) -> Option<&FamilyParameters> {
        self.families.iter().find(|family| &family.target == target)
    }

    pub fn family_of(&self, family: &LookId) -> Option<&FamilyParameters> {
        self.families
            .iter()
            .find(|candidate| &candidate.target.family == family)
    }

    pub fn body(&self, id: &BodyId) -> Option<&BodyParameters> {
        self.bodies.iter().find(|body| &body.id == id)
    }

    pub fn realization(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<&RealizationParameters> {
        self.realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
    }

    pub fn body_warm(&self, id: &BodyId) -> Option<BodyWarmStart> {
        self.state
            .bodies
            .iter()
            .find(|body| &body.id == id)
            .map(|body| body.state.clone())
    }

    pub fn realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.state
            .realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
            .map(|realization| realization.state.clone())
    }

    pub fn family_warm(&self, target: &FamilyTargetId) -> Option<FamilyResume> {
        self.state
            .families
            .iter()
            .find(|family| &family.target == target)
            .cloned()
    }

    pub fn published_body_warm(&self, id: &BodyId) -> Option<BodyWarmStart> {
        self.state
            .published_bodies
            .iter()
            .find(|body| &body.id == id)
            .map(|body| body.state.clone())
    }

    pub fn published_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.state
            .published_realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
            .map(|realization| realization.state.clone())
    }

    pub fn numerically_publishable(&self) -> bool {
        self.diagnostics.converged
            && self
                .diagnostics
                .body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
            && self
                .diagnostics
                .native_body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
    }
}

impl RealizationFit {
    pub fn body(&self, id: &BodyId) -> Option<&BodyParameters> {
        self.bodies.iter().find(|body| &body.id == id)
    }

    pub fn realization(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<&RealizationParameters> {
        self.realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
    }

    pub fn body_warm(&self, id: &BodyId) -> Option<BodyWarmStart> {
        self.state
            .bodies
            .iter()
            .find(|body| &body.id == id)
            .map(|body| body.state.clone())
    }

    pub fn realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.state
            .realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
            .map(|realization| realization.state.clone())
    }

    pub fn published_body_warm(&self, id: &BodyId) -> Option<BodyWarmStart> {
        self.state
            .published_bodies
            .iter()
            .find(|body| &body.id == id)
            .map(|body| body.state.clone())
    }

    pub fn published_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.state
            .published_realizations
            .iter()
            .find(|realization| &realization.id == id && &realization.target == target)
            .map(|realization| realization.state.clone())
    }

    pub fn numerically_publishable(&self) -> bool {
        self.diagnostics.converged
            && self
                .diagnostics
                .native_body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
            && self
                .diagnostics
                .body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
    }

    pub fn native_publishable(&self) -> bool {
        self.diagnostics.native_not_fitted.is_none()
            && self
                .realizations
                .iter()
                .any(|realization| realization.native_sample_counts.used > 0)
            && self
                .diagnostics
                .native_body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
    }

    pub fn recipe_publishable(&self) -> bool {
        self.realizations
            .iter()
            .any(|realization| realization.recipe_fitted)
            && self
                .diagnostics
                .body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
    }
}

/// A constant `T` offset and a constant `log G` offset over the whole layer.
pub fn firmware_look(look: &Look, offset: [f64; FIRMWARE_PARAMETERS]) -> Look {
    let mut out = look.clone();
    if let Tone::Spline { c0, beta } = &look.tone
        && let Ok(tone) = Tone::spline(c0 + offset[0], *beta)
    {
        out.tone = tone;
    }
    for value in &mut out.color.g.plane {
        *value += offset[1];
    }
    for value in &mut out.color.g.volume {
        *value += offset[1];
    }
    out
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct BodyState {
    delta: Delta6,
    xi: Vec<(ExposureModeId, f64)>,
    omega: Vec<(WbModeClass, [f64; 2])>,
}

impl BodyState {
    fn initial(body: &BodyData) -> Self {
        match &body.warm {
            Some(warm) => Self::from_warm(warm),
            None => Self {
                delta: body.transform.delta(),
                xi: Vec::new(),
                omega: Vec::new(),
            },
        }
    }

    fn from_warm(warm: &BodyWarmStart) -> Self {
        Self {
            delta: warm.delta,
            xi: warm
                .exposure
                .iter()
                .map(|offset| (offset.mode, offset.offset))
                .collect(),
            omega: warm.wb.clone(),
        }
    }

    fn to_warm(&self) -> BodyWarmStart {
        BodyWarmStart {
            delta: self.delta,
            exposure: self
                .xi
                .iter()
                .map(|(mode, offset)| ExposureOffset {
                    mode: *mode,
                    offset: *offset,
                })
                .collect(),
            wb: self.omega.clone(),
        }
    }

    fn xi(&self, mode: ExposureModeId) -> f64 {
        self.xi
            .iter()
            .find(|(candidate, _)| *candidate == mode)
            .map_or(0.0, |(_, value)| *value)
    }

    fn omega(&self, class: WbModeClass) -> [f64; 2] {
        self.omega
            .iter()
            .find(|(candidate, _)| *candidate == class)
            .map_or([0.0; 2], |(_, value)| *value)
    }
}

fn native_images(realization: &RealizationData) -> Vec<usize> {
    realization
        .images
        .iter()
        .enumerate()
        .filter(|(_, tag)| tag.image.intent == ImageIntent::Native)
        .map(|(index, _)| index)
        .collect()
}

/// The realization's control response over the values its `active` images state, with
/// `fitted`'s response for the values it holds. Without a model in the input the
/// realization has none.
fn evidence_response(
    realization: &RealizationData,
    fitted: Option<&ControlResponseModel>,
    active: &[usize],
) -> Option<ControlResponseModel> {
    let base = realization.model.as_ref()?;
    let base = match fitted {
        Some(fitted) => base.overlaid(fitted),
        None => base.clone(),
    };
    let restricted = base.restricted(
        active
            .iter()
            .map(|index| &realization.images[*index].image.settings),
    );
    (!restricted.parameter_ids().is_empty()).then_some(restricted)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RealizationState {
    clip: f64,
    nuisances: Vec<[f64; 3]>,
    response: Option<ControlResponseModel>,
    #[serde(with = "native_stage::memo_response_covariance")]
    response_covariance: Option<looklab_model::file::ResponseCovarianceEstimate>,
    coefficients: Vec<f64>,
    damping: f64,
    #[serde(default)]
    local_firmware: Option<LocalFirmwareState>,
    /// Per original image, ordinals in the fixed prior-eligible row order.
    #[serde(skip)]
    pinned_look_exclusions: Vec<Option<PinnedLookEligibility>>,
}

impl RealizationState {
    fn initial(realization: &RealizationData, clip: f64) -> Self {
        match &realization.warm {
            Some(warm) => Self::from_warm(warm, realization),
            None => Self {
                clip,
                nuisances: vec![[0.0; 3]; realization.images.len()],
                response: evidence_response(realization, None, &native_images(realization)),
                response_covariance: None,
                coefficients: Vec::new(),
                damping: 1e-3,
                local_firmware: None,
                pinned_look_exclusions: Vec::new(),
            },
        }
    }

    fn from_warm(warm: &RealizationWarmStart, realization: &RealizationData) -> Self {
        let images = realization.images.len();
        let nuisances = if warm.nuisances.len() == images {
            warm.nuisances
                .iter()
                .map(|nuisance| [nuisance.exposure, nuisance.wb_log_r, nuisance.wb_log_b])
                .collect()
        } else {
            vec![[0.0; 3]; images]
        };
        Self {
            clip: warm.clip_k,
            nuisances,
            response: evidence_response(
                realization,
                warm.response.as_ref(),
                &native_images(realization),
            ),
            response_covariance: None,
            coefficients: warm.coefficients.clone(),
            damping: warm.damping,
            local_firmware: None,
            pinned_look_exclusions: Vec::new(),
        }
    }

    fn to_warm(&self, realization: &RealizationData) -> RealizationWarmStart {
        let nuisances = realization
            .images
            .iter()
            .enumerate()
            .map(|(index, tag)| ImageNuisances {
                exposure: self.nuisances.get(index).copied().unwrap_or([0.0; 3])[0],
                wb_log_r: self.nuisances.get(index).copied().unwrap_or([0.0; 3])[1],
                wb_log_b: self.nuisances.get(index).copied().unwrap_or([0.0; 3])[2],
                exposure_mode: tag.image.exposure_mode,
                contributor: tag.image.contributor,
                weight: tag.image.trust_weight,
            })
            .collect();
        RealizationWarmStart {
            clip_k: self.clip,
            nuisances,
            damping: self.damping,
            response: self.response.clone(),
            coefficients: self.coefficients.clone(),
        }
    }
}

fn pinned_look_exclusions(states: &[RealizationState]) -> Vec<SampleExclusion> {
    let samples = states
        .iter()
        .flat_map(|state| state.pinned_look_exclusions.iter().flatten())
        .map(|eligibility| eligibility.rows.len())
        .sum();
    SampleExclusion::pinned_look_domain(samples)
}

fn no_usable_capture(states: &[RealizationState]) -> bool {
    if states.iter().any(|state| {
        state.local_firmware.as_ref().is_some_and(|local| {
            local
                .reference
                .as_ref()
                .is_none_or(|reference| !local.offsets.contains_key(reference))
        })
    }) {
        return true;
    }
    let mut records = states
        .iter()
        .flat_map(|state| state.pinned_look_exclusions.iter().flatten());
    records.next().is_some_and(|first| {
        first.record.unusable.is_some() && records.all(|record| record.record.unusable.is_some())
    })
}

fn local_recipe_supported(
    realization: &RealizationData,
    state: &RealizationState,
    tag: &HierImage,
) -> bool {
    let Some(local) = &state.local_firmware else {
        return true;
    };
    local.offsets.contains_key(&tag.firmware)
        && realization
            .images
            .iter()
            .enumerate()
            .any(|(index, native)| {
                native.image.intent == ImageIntent::Native
                    && native.firmware == tag.firmware
                    && state
                        .pinned_look_exclusions
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some_and(|record| {
                            record.record.unusable.is_none() && record.record.used > 0
                        })
            })
}

fn stage_not_fitted(
    realization: &RealizationData,
    state: &RealizationState,
    intent: ImageIntent,
) -> bool {
    let mut records = state
        .pinned_look_exclusions
        .iter()
        .flatten()
        .filter(|entry| realization.images[entry.record.image].image.intent == intent);
    records.next().is_some_and(|first| {
        first.record.unusable.is_some() && records.all(|entry| entry.record.unusable.is_some())
    })
}

fn recipe_not_fitted(realization: &RealizationData, state: &RealizationState) -> bool {
    if state.local_firmware.is_some()
        && realization
            .images
            .iter()
            .any(|tag| tag.image.intent == ImageIntent::Recipe)
        && !realization.images.iter().any(|tag| {
            tag.image.intent == ImageIntent::Recipe
                && local_recipe_supported(realization, state, tag)
        })
    {
        return true;
    }
    stage_not_fitted(realization, state, ImageIntent::Recipe)
}

fn all_recipe_captures_unusable(input: &HierInput, states: &[RealizationState]) -> bool {
    if states.iter().any(|state| state.local_firmware.is_some()) {
        return input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .zip(states)
            .filter(|(realization, _)| {
                realization
                    .images
                    .iter()
                    .any(|tag| tag.image.intent == ImageIntent::Recipe)
            })
            .all(|(realization, state)| recipe_not_fitted(realization, state));
    }
    let mut records = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .zip(states)
        .flat_map(|(realization, state)| {
            state
                .pinned_look_exclusions
                .iter()
                .flatten()
                .filter(move |entry| {
                    realization.images[entry.record.image].image.intent == ImageIntent::Recipe
                })
        });
    records.next().is_some_and(|first| {
        first.record.unusable.is_some() && records.all(|entry| entry.record.unusable.is_some())
    })
}

#[derive(Clone, Debug)]
struct BodyLayout {
    delta: [usize; 6],
    xi: Vec<Option<usize>>,
    omega: Vec<[Option<usize>; 2]>,
    mode_ids: Vec<ExposureModeId>,
    wb_ids: Vec<WbModeClass>,
    fixed: bool,
    /// Whether the shared `Δ` coordinates are free; a one-body component fixes them at the gauge.
    delta_free: bool,
    clip: usize,
    image: Vec<[usize; 3]>,
    active: Vec<usize>,
    capture_prior_weights: Vec<f64>,
    exposure_weights: Vec<BodyExposureWeight>,
    response: Vec<usize>,
    /// Lower bound of each response coordinate; empty when unbounded.
    response_lower: Vec<f64>,
    firmware: Vec<(FirmwareId, [usize; 2])>,
    total: usize,
    offset: usize,
}

#[derive(Clone, Copy, Debug)]
struct BodyExposureWeight {
    mode: usize,
    slot: usize,
    image: usize,
    weight: f64,
    target: f64,
}

impl BodyLayout {
    /// The shared coordinates occupy `0..self.clip`.
    fn shared_total(&self) -> usize {
        self.clip
    }

    fn local_total(&self) -> usize {
        self.total - self.shared_total()
    }
}

struct BodyUncertainty {
    bread: Vec<f64>,
    scores: Vec<Vec<f64>>,
}

struct BodyPass {
    gradient: Vec<f64>,
    hessian: Vec<f64>,
    /// Forward error bound from sample and prior accumulation.
    gradient_error: Vec<f64>,
    /// Absolute row sum used for the free-coordinate Hessian error bound.
    hessian_abs: Vec<f64>,
    /// Sequential operation count used by the Hessian error bound.
    hessian_terms: usize,
    cost: f64,
    pairs: Vec<Vec<SigmaSample>>,
    infeasible: bool,
}

/// One realization's inputs inside the joint body objective.
struct BodyBlock {
    realization_index: usize,
    state_index: usize,
    active: Vec<usize>,
    problem: Problem,
    spaces: Vec<RgbSpace>,
    layout: BodyLayout,
    template: Option<ControlResponseModel>,
    response_penalty: Vec<(usize, usize, f64)>,
}

/// Shared body coordinates plus every affected realization, evaluated as one objective.
struct BodyObjective {
    blocks: Vec<BodyBlock>,
    shared_total: usize,
    sample_cost: f64,
}

/// A joint step: one shared vector and one realization-local vector per block.
struct JointStep {
    shared: Vec<f64>,
    locals: Vec<Vec<f64>>,
    multipliers: Vec<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyStatus {
    Complete,
    WorkLimit,
    Infeasible,
}

struct BodyOutcome {
    pairs: Vec<Vec<SigmaSample>>,
    evaluations: usize,
    decrement: Option<f64>,
    status: BodyStatus,
    plateau: bool,
    progressed: bool,
}

fn cost_improved(before: f64, after: f64) -> bool {
    before.is_finite() && after.is_finite() && before - after > 1e-12 * before.abs().max(1.0)
}

fn contributor_index(contributors: &[ContributorId], id: ContributorId) -> usize {
    contributors
        .iter()
        .position(|candidate| *candidate == id)
        .unwrap_or(0)
}

fn unique_modes(images: &[HierImage], active: &[usize]) -> Vec<ExposureModeId> {
    let mut modes = Vec::new();
    for index in active {
        let mode = images[*index].image.exposure_mode;
        if !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    modes
}

fn unique_wb_modes(images: &[HierImage], active: &[usize]) -> Vec<WbModeClass> {
    let mut modes = Vec::new();
    for index in active {
        let mode = images[*index].wb_mode;
        if !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    modes
}

#[allow(clippy::too_many_arguments)]
fn body_layout(
    active: &[usize],
    modes: &[ExposureModeId],
    wb_modes: &[WbModeClass],
    gauge: &ComponentGauge,
    designated: bool,
    body: &BodyId,
    options: &HierOptions,
    delta_free: bool,
    fixed: bool,
    response_count: usize,
    offset: usize,
    firmware_keys: Vec<FirmwareId>,
) -> BodyLayout {
    let mut next = 0usize;
    let mut alloc = || {
        let index = next;
        next += 1;
        index
    };
    let delta = if fixed || !delta_free {
        [0usize; 6]
    } else {
        core::array::from_fn(|_| alloc())
    };
    let (xi, omega, mode_ids, wb_ids) = if fixed {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new())
    } else {
        let xi: Vec<Option<usize>> = modes
            .iter()
            .map(|mode| {
                if reference_exposure(body, *mode, gauge, designated, options) {
                    None
                } else {
                    Some(alloc())
                }
            })
            .collect();
        let omega: Vec<[Option<usize>; 2]> = wb_modes
            .iter()
            .map(|mode| {
                if reference_wb(body, *mode, gauge, designated, options) {
                    [None, None]
                } else {
                    [Some(alloc()), Some(alloc())]
                }
            })
            .collect();
        (xi, omega, modes.to_vec(), wb_modes.to_vec())
    };
    let clip = alloc();
    let image = active.iter().map(|_| [alloc(), alloc(), alloc()]).collect();
    let response = (0..response_count).map(|_| alloc()).collect();
    let firmware = firmware_keys
        .into_iter()
        .map(|key| (key, [alloc(), alloc()]))
        .collect();
    BodyLayout {
        delta,
        xi,
        omega,
        mode_ids,
        wb_ids,
        fixed,
        delta_free: delta_free && !fixed,
        clip,
        image,
        active: active.to_vec(),
        capture_prior_weights: vec![1.0; active.len()],
        exposure_weights: Vec::new(),
        response,
        response_lower: Vec::new(),
        firmware,
        total: next,
        offset,
    }
}

/// Adds the sample-weighted domain-penalty gradient and Gauss-Newton curvature
#[allow(clippy::too_many_arguments)]
fn accumulate_domain_penalty(
    gradient: &mut [f64],
    gradient_abs: &mut [f64],
    hessian: &mut [f64],
    hessian_abs: &mut [f64],
    total: usize,
    buffer: &[(u32, [f64; 3], [f64; DOMAIN_AXES])],
    weight: f64,
    penalty: &PenaltyDerivatives,
) {
    for (position, (left, _, left_axis)) in buffer.iter().enumerate() {
        let mut term = 0.0;
        for axis in 0..DOMAIN_AXES {
            term += penalty.gradient[axis] * left_axis[axis];
        }
        gradient[*left as usize] += weight * term;
        gradient_abs[*left as usize] += (weight * term).abs();
        let base = *left as usize * total;
        for (right, _, right_axis) in buffer.iter().skip(position) {
            let mut curvature = 0.0;
            for axis in 0..DOMAIN_AXES {
                if left_axis[axis] == 0.0 {
                    continue;
                }
                for other in 0..DOMAIN_AXES {
                    curvature +=
                        penalty.gn_hessian[axis][other] * left_axis[axis] * right_axis[other];
                }
            }
            let value = weight * curvature;
            hessian[base + *right as usize] += value;
            hessian_abs[*left as usize] += value.abs();
            if right != left {
                hessian[*right as usize * total + *left as usize] += value;
                hessian_abs[*right as usize] += value.abs();
            }
        }
    }
}

#[derive(Clone, Debug)]
struct DeltaGaugeTerm {
    precision: f64,
    weights: Vec<f64>,
    deltas: Vec<[f64; 6]>,
    /// Component slot of the body being evaluated.
    body: usize,
}

fn delta_gauge_weights(bodies: &[BodyData], members: &[usize]) -> Option<(Vec<f64>, f64)> {
    let counts: Vec<f64> = members
        .iter()
        .map(|index| {
            bodies[*index]
                .realizations
                .iter()
                .flat_map(|realization| realization.images.iter())
                .filter(|tag| tag.image.intent == ImageIntent::Native)
                .count() as f64
        })
        .collect();
    let total: f64 = counts.iter().sum();
    if total <= 0.0 {
        return None;
    }
    let weights: Vec<f64> = counts.iter().map(|count| count / total).collect();
    let mut precision = f64::INFINITY;
    for &index in members {
        let matrix = bodies[index].transform.covariance().precision().ok()?;
        precision = precision.min(delta_floor(&matrix));
    }
    (precision.is_finite() && precision > 0.0).then_some((weights, precision))
}

fn delta_gauge_term(
    bodies: &[BodyData],
    members: &[usize],
    body_index: usize,
    body_states: &[BodyState],
    gauge: &ComponentGauge,
) -> Option<DeltaGaugeTerm> {
    if gauge.anchored_delta {
        return None;
    }
    let (weights, precision) = delta_gauge_weights(bodies, members)?;
    let body = members.iter().position(|index| *index == body_index)?;
    Some(DeltaGaugeTerm {
        precision,
        weights,
        deltas: members
            .iter()
            .map(|index| body_states[*index].delta.params())
            .collect(),
        body,
    })
}

fn realized_body_look(
    realization: &RealizationData,
    image: usize,
    terms: &[ResponseTerm],
    state: &RealizationState,
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
) -> Result<(Look, [crate::predict::ToneClamp; TONE_COEFS])> {
    let base = looks
        .get(&realization.target.family)
        .cloned()
        .unwrap_or_else(Look::colorimetric);
    let key = realization.firmware_key(&realization.images[image].firmware);
    let offset = if let Some(local) = &state.local_firmware {
        *local
            .offsets
            .get(&realization.images[image].firmware)
            .ok_or_else(|| FitError::Firmware("unsupported local firmware arm".to_owned()))?
    } else {
        firmware.get(&key).copied().unwrap_or([0.0; 2])
    };
    let look = firmware_look(&base, offset);
    let mut delta = Delta::default();
    for term in terms {
        if let Some(layer) = term.component.layer() {
            let value = state.coefficients.get(term.index).copied().unwrap_or(0.0);
            delta.add(layer, term.feature, value * term.phi);
        }
    }
    let tone_clamp = match look.tone.betas() {
        Some(beta)
            if terms
                .iter()
                .any(|term| term.component == ResponseComponent::Tone && term.feature > 0) =>
        {
            crate::problem::response_tone_clamp(
                core::array::from_fn(|k| beta[k]),
                terms,
                &state.coefficients,
            )
        }
        _ => [crate::predict::ToneClamp::Interior; TONE_COEFS],
    };
    Ok((delta.apply(&look)?, tone_clamp))
}

fn body_image_context(
    tag: &HierImage,
    nuisance: [f64; 3],
    terms: &[ResponseTerm],
    coefficients: &[f64],
    body_state: &BodyState,
    space: RgbSpace,
    tone_clamp: [crate::predict::ToneClamp; TONE_COEFS],
) -> ImageCtx {
    let xi = body_state.xi(tag.image.exposure_mode);
    let omega = body_state.omega(tag.wb_mode);
    let mut log_r = omega[0] + nuisance[1];
    let mut log_b = omega[1] + nuisance[2];
    for term in terms {
        let value = coefficients.get(term.index).copied().unwrap_or(0.0) * term.phi;
        match term.component {
            ResponseComponent::WbR => log_r += value,
            ResponseComponent::WbB => log_b += value,
            _ => {}
        }
    }
    let a0 = tag.image.transform;
    ImageCtx {
        transform: a0.mul(&body_state.delta.transform()),
        a0,
        space,
        exposure_scale: libm::pow(2.0, xi + nuisance[0]),
        wb_r: libm::exp(log_r),
        wb_b: libm::exp(log_b),
        tone_clamp,
    }
}

fn screen_pinned_body_rows(
    objective: &BodyObjective,
    body: &BodyData,
    body_state: &BodyState,
    states: &mut [RealizationState],
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
) -> Result<bool> {
    let mut changed = false;
    for block in &objective.blocks {
        let realization = &body.realizations[block.realization_index];
        let state = &mut states[block.state_index];
        if state.pinned_look_exclusions.is_empty()
            || block
                .active
                .iter()
                .all(|&index| state.pinned_look_exclusions[index].is_some())
        {
            continue;
        }
        for (position, &original) in block.active.iter().enumerate() {
            if state.pinned_look_exclusions[original].is_some() {
                continue;
            }
            let terms = &block.problem.terms[position];
            let (look, clamp) =
                realized_body_look(realization, original, terms, state, looks, firmware)?;
            let context = body_image_context(
                &realization.images[original],
                state.nuisances[original],
                terms,
                &state.coefficients,
                body_state,
                block.spaces[position],
                clamp,
            );
            let rows = &block.problem.samples[block.problem.images[position].samples.clone()];
            let mut excluded = Vec::new();
            let mut retained_mass = false;
            for (ordinal, sample) in rows.iter().enumerate() {
                if crate::predict::predict_only(
                    &look,
                    &context,
                    sample.rgb,
                    state.clip,
                    &sample.target,
                )
                .is_err()
                {
                    excluded.push(ordinal);
                } else {
                    retained_mass |= sample.weight > 0.0;
                }
            }
            changed |= !excluded.is_empty();
            state.pinned_look_exclusions[original] = Some(PinnedLookEligibility::new(
                original,
                rows.len(),
                excluded,
                retained_mass,
                state.nuisances[original],
            ));
        }
    }
    Ok(changed)
}

fn body_derivatives(
    buffer: &mut Vec<(u32, [f64; 3], [f64; DOMAIN_AXES])>,
    jac: &Jac,
    axis_terms: &[[f64; DOMAIN_AXES]],
    map: &[u32],
    problem_layout: &Layout,
    firmware_columns: Option<[usize; 2]>,
) {
    buffer.clear();
    let mut firmware_derivatives = [[0.0; 3]; 2];
    let mut firmware_axes = [[0.0; DOMAIN_AXES]; 2];
    let gain_end = problem_layout.g.start + S_COEFS + VOLUME_COEFS;
    for (index, (&column, derivative)) in jac.cols.iter().zip(&jac.derivs).enumerate() {
        let column = column as usize;
        if firmware_columns.is_some() {
            let axis = if column == problem_layout.tone_c0 {
                Some(0)
            } else if (problem_layout.g.start..gain_end).contains(&column) {
                Some(1)
            } else {
                None
            };
            if let Some(axis) = axis {
                for (value, delta) in firmware_derivatives[axis].iter_mut().zip(derivative) {
                    *value += delta;
                }
                for (value, delta) in firmware_axes[axis].iter_mut().zip(axis_terms[index]) {
                    *value += delta;
                }
            }
        }
        let local = map[column];
        if local != u32::MAX {
            buffer.push((local, *derivative, axis_terms[index]));
        }
    }
    if let Some(columns) = firmware_columns {
        for (axis, column) in columns.into_iter().enumerate() {
            buffer.push((
                column as u32,
                firmware_derivatives[axis],
                firmware_axes[axis],
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn body_pass(
    body: &BodyData,
    realization: &RealizationData,
    active: &[usize],
    samples: &[Sample],
    problem_layout: &Layout,
    spaces: &[RgbSpace],
    terms: &[Vec<ResponseTerm>],
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    layout: &BodyLayout,
    body_state: &BodyState,
    state: &RealizationState,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    delta_precision: &[[f64; 6]; 6],
    include_body_terms: bool,
    gauge: Option<&DeltaGaugeTerm>,
    response_penalty: &[(usize, usize, f64)],
    mut uncertainty: Option<&mut BodyUncertainty>,
    mut firmware_sink: Option<&mut dyn FirmwareDataSink>,
) -> Result<BodyPass> {
    let total = layout.total;
    let mut gradient = vec![0.0_f64; total];
    let mut gradient_abs = vec![0.0_f64; total];
    let mut hessian = vec![0.0_f64; total * total];
    let mut hessian_abs = vec![0.0_f64; total];
    let mut cost = 0.0;
    let mut infeasible = false;
    let mut pairs: Vec<Vec<SigmaSample>> = vec![Vec::new(); contributors.len()];
    let mut map = vec![u32::MAX; problem_layout.total + total];
    let mut local_of = vec![u32::MAX; total];
    for (local, global) in local_indices(layout).iter().enumerate() {
        map[layout.offset + global] = local as u32;
        local_of[*global] = local as u32;
    }
    for (index, global) in layout.response.iter().enumerate() {
        map[problem_layout.response.start + index] = local_of[*global];
    }

    struct ActiveLook {
        look: Look,
        tone_clamp: [crate::predict::ToneClamp; TONE_COEFS],
        contributor: usize,
        profile_noise: bool,
    }
    let active_looks: Vec<ActiveLook> = (0..active.len())
        .map(|position| {
            let (look, tone_clamp) = realized_body_look(
                realization,
                active[position],
                &terms[position],
                state,
                looks,
                firmware,
            )?;
            let id = realization.images[active[position]].image.contributor;
            Ok(ActiveLook {
                look,
                tone_clamp,
                contributor: contributor_index(contributors, id),
                profile_noise: !options.pinned_sigma.contains_key(&id),
            })
        })
        .collect::<Result<_>>()?;

    let mut jac = Jac::default();
    let mut buffer = Vec::new();
    for sample in samples {
        let position = sample.image as usize;
        let body_index = active[position];
        let tag = &realization.images[body_index];
        let nuisance = state.nuisances[body_index];
        let mode_position = layout
            .mode_ids
            .iter()
            .position(|mode| *mode == tag.image.exposure_mode);
        let wb_position = layout.wb_ids.iter().position(|mode| *mode == tag.wb_mode);
        let active = &active_looks[position];
        let ActiveLook {
            look, tone_clamp, ..
        } = active;
        let context = body_image_context(
            tag,
            nuisance,
            &terms[position],
            &state.coefficients,
            body_state,
            spaces[position],
            *tone_clamp,
        );
        let columns = ColumnMap {
            mode: None,
            image: Some(layout.image[position][0] + layout.offset),
            wb_r: Some(layout.image[position][1] + layout.offset),
            wb_b: Some(layout.image[position][2] + layout.offset),
            clip: None,
            exposure_extra: mode_position
                .and_then(|slot| layout.xi[slot])
                .map(|index| index + layout.offset),
            wb_r_extra: wb_position
                .and_then(|slot| layout.omega[slot][0])
                .map(|index| index + layout.offset),
            wb_b_extra: wb_position
                .and_then(|slot| layout.omega[slot][1])
                .map(|index| index + layout.offset),
            clip_extra: Some(layout.clip + layout.offset),
            delta: layout
                .delta_free
                .then(|| layout.delta.map(|index| index + layout.offset)),
            second: false,
            curvature: false,
        };
        let mut evaluated = evaluate_sample(
            look,
            problem_layout,
            &context,
            &columns,
            sample.rgb,
            state.clip,
            &terms[position],
            &sample.target,
            &mut jac,
        );
        let contributor = active.contributor;
        let profile_noise = active.profile_noise;
        let firmware_columns = layout
            .firmware
            .iter()
            .find(|(key, _)| key == &tag.firmware)
            .map(|(_, columns)| *columns);
        if let Some(sink) = &mut firmware_sink
            && sample.weight > 0.0
            && evaluated.violation.is_none()
        {
            body_derivatives(
                &mut buffer,
                &jac,
                &evaluated.axis_terms,
                &map,
                problem_layout,
                firmware_columns,
            );
            sink.observe(FirmwareDataRow {
                sample,
                image_index: body_index,
                contributor,
                log_sigma: sigma[contributor],
                profile_noise,
                residual: evaluated.residual,
                derivatives: &buffer,
                penalty: evaluated.penalty.as_ref(),
            })?;
        }
        let mut observed = crate::observation::PositiveObserved::IDENTITY;
        let slab_row = match sample.observation.slab() {
            Some(slab) if evaluated.violation.is_none() => {
                let row = crate::observation::apply(
                    slab,
                    sample.weight,
                    libm::exp(sigma[contributor]),
                    options.fit.nu,
                    &mut evaluated,
                    &mut jac,
                    uncertainty.is_some().then_some(&mut observed),
                );
                if row.is_none() {
                    infeasible = true;
                    cost = f64::INFINITY;
                    continue;
                }
                row
            }
            _ => None,
        };
        let residual = evaluated.residual;
        let Some(penalty) = evaluated.penalty.as_ref() else {
            infeasible = true;
            cost = f64::INFINITY;
            continue;
        };
        let feasible = penalty.value.is_finite()
            && penalty.gradient.iter().all(|value| value.is_finite())
            && penalty
                .hessian
                .iter()
                .flatten()
                .all(|value| value.is_finite())
            && penalty
                .gn_hessian
                .iter()
                .flatten()
                .all(|value| value.is_finite())
            && evaluated.axis_terms.len() == jac.cols.len()
            && evaluated
                .axis_terms
                .iter()
                .all(|axis| axis.iter().all(|value| value.is_finite()))
            && jac
                .derivs
                .iter()
                .all(|derivative| derivative.iter().all(|value| value.is_finite()));
        if !feasible {
            infeasible = true;
            cost = f64::INFINITY;
            continue;
        }
        let squared =
            residual[0] * residual[0] + residual[1] * residual[1] + residual[2] * residual[2];
        let weight = sample.weight;
        let contribution = match &slab_row {
            Some(row) => {
                cost += weight * (row.value + penalty.value);
                if profile_noise && weight > 0.0 {
                    pairs[contributor].push(SigmaSample::Slab(row.sigma));
                }
                weight
            }
            None => {
                let variance = libm::exp(2.0 * sigma[contributor]);
                let nu = options.fit.nu;
                if uncertainty.is_some() {
                    observed = crate::observation::PositiveObserved::point(residual, nu * variance);
                }
                let ratio = squared / (nu * variance);
                let alpha = (nu + 3.0) / (nu * variance + squared);
                cost += weight
                    * (0.5 * (nu + 3.0) * libm::log1p(ratio)
                        + 1.5 * libm::log(variance)
                        + penalty.value);
                if profile_noise && weight > 0.0 {
                    pairs[contributor].push(SigmaSample::Point { weight, squared });
                }
                weight * alpha
            }
        };

        body_derivatives(
            &mut buffer,
            &jac,
            &evaluated.axis_terms,
            &map,
            problem_layout,
            firmware_columns,
        );
        for (a, (left, left_derivative, _)) in buffer.iter().enumerate() {
            let base = *left as usize * total;
            for (right, right_derivative, _) in buffer.iter().skip(a) {
                let dot = left_derivative[0] * right_derivative[0]
                    + left_derivative[1] * right_derivative[1]
                    + left_derivative[2] * right_derivative[2];
                let value = contribution * dot;
                hessian[base + *right as usize] += value;
                hessian_abs[*left as usize] += value.abs();
                if right != left {
                    hessian[*right as usize * total + *left as usize] += value;
                    hessian_abs[*right as usize] += value.abs();
                }
            }
            let term = left_derivative[0] * residual[0]
                + left_derivative[1] * residual[1]
                + left_derivative[2] * residual[2];
            gradient[*left as usize] += contribution * term;
            gradient_abs[*left as usize] += (contribution * term).abs();
        }
        accumulate_domain_penalty(
            &mut gradient,
            &mut gradient_abs,
            &mut hessian,
            &mut hessian_abs,
            total,
            &buffer,
            weight,
            penalty,
        );
        if let Some(uncertainty) = &mut uncertainty {
            let score = &mut uncertainty.scores[position];
            for (a, (left, derivative, axis)) in buffer.iter().enumerate() {
                let left = *left as usize;
                score[left] += contribution * crate::solve::dot(derivative, &residual);
                let transformed = observed.transform(*derivative);
                for (right, right_derivative, right_axis) in buffer.iter().skip(a) {
                    let right = *right as usize;
                    let mut value = contribution
                        * crate::solve::dot(&transformed, &observed.transform(*right_derivative));
                    for (i, &coefficient) in axis.iter().enumerate() {
                        for (j, &other) in right_axis.iter().enumerate() {
                            value += weight * coefficient * penalty.gn_hessian[i][j] * other;
                        }
                    }
                    uncertainty.bread[left * total + right] += value;
                    if left != right {
                        uncertainty.bread[right * total + left] += value;
                    }
                }
            }
        }
    }

    let exposure_sd = options.fit.exposure_prior_sd;
    let wb_sd = options.fit.capture_wb_prior_sd.0;
    let body_wb_sd = options.fit.body_wb_prior_sd.0;
    let mode_sd = options.fit.exposure_mode_prior_sd;
    if include_body_terms && layout.delta_free {
        let delta_params = body_state.delta.params();
        for (index, value) in delta_params.iter().enumerate() {
            let mut quadratic = 0.0;
            for (other, precision) in delta_precision[index].iter().enumerate() {
                gradient[layout.delta[index]] += precision * delta_params[other];
                gradient_abs[layout.delta[index]] += (precision * delta_params[other]).abs();
                hessian[layout.delta[index] * total + layout.delta[other]] += precision;
                hessian_abs[layout.delta[index]] += precision.abs();
                if index != other {
                    hessian_abs[layout.delta[other]] += precision.abs();
                }
                quadratic += precision * delta_params[other];
            }
            cost += 0.5 * value * quadratic;
        }
        if let Some(gauge) = gauge {
            let current = body_state.delta.params();
            let mut mean = [0.0_f64; 6];
            for (slot, weight) in gauge.weights.iter().enumerate() {
                let delta = if slot == gauge.body {
                    current
                } else {
                    gauge.deltas[slot]
                };
                for (channel, value) in delta.iter().enumerate() {
                    mean[channel] += weight * value;
                }
            }
            let weight = gauge.weights[gauge.body];
            for (channel, value) in mean.iter().enumerate() {
                let gradient_value = gauge.precision * weight * value;
                gradient[layout.delta[channel]] += gradient_value;
                gradient_abs[layout.delta[channel]] += gradient_value.abs();
                let curvature = gauge.precision * weight * weight;
                hessian[layout.delta[channel] * total + layout.delta[channel]] += curvature;
                hessian_abs[layout.delta[channel]] += curvature;
            }
            cost += 0.5 * gauge.precision * mean.iter().map(|value| value * value).sum::<f64>();
        }
    }
    if include_body_terms {
        for (position, mode) in layout.mode_ids.iter().enumerate() {
            if let Some(index) = layout.xi[position] {
                let value = body_state.xi(*mode) - body.nominal_mode_offset(*mode);
                gradient[index] += value / (mode_sd * mode_sd);
                gradient_abs[index] += (value / (mode_sd * mode_sd)).abs();
                hessian[index * total + index] += 1.0 / (mode_sd * mode_sd);
                hessian_abs[index] += 1.0 / (mode_sd * mode_sd);
                cost += 0.5 * value * value / (mode_sd * mode_sd);
            }
        }
        for (position, class) in layout.wb_ids.iter().enumerate() {
            let values = body_state.omega(*class);
            for channel in 0..2 {
                if let Some(index) = layout.omega[position][channel] {
                    let value = values[channel];
                    gradient[index] += value / (body_wb_sd * body_wb_sd);
                    gradient_abs[index] += (value / (body_wb_sd * body_wb_sd)).abs();
                    hessian[index * total + index] += 1.0 / (body_wb_sd * body_wb_sd);
                    hessian_abs[index] += 1.0 / (body_wb_sd * body_wb_sd);
                    cost += 0.5 * value * value / (body_wb_sd * body_wb_sd);
                }
            }
        }
    }
    let (clip_mean, clip_sd) = options.fit.clip_prior;
    {
        let value = state.clip - clip_mean;
        gradient[layout.clip] += value / (clip_sd * clip_sd);
        gradient_abs[layout.clip] += (value / (clip_sd * clip_sd)).abs();
        hessian[layout.clip * total + layout.clip] += 1.0 / (clip_sd * clip_sd);
        hessian_abs[layout.clip] += 1.0 / (clip_sd * clip_sd);
        cost += 0.5 * value * value / (clip_sd * clip_sd);
    }
    for (position, body_index) in active.iter().enumerate() {
        let nuisance = state.nuisances[*body_index];
        let hint = realization.images[*body_index]
            .image
            .exposure_hint
            .clamp(-8.0, 8.0);
        let columns = layout.image[position];
        let weight = layout.capture_prior_weights[position];
        let exposure_precision = weight / (exposure_sd * exposure_sd);
        let wb_precision = weight / (wb_sd * wb_sd);
        let delta = nuisance[0] - hint;
        gradient[columns[0]] += delta * exposure_precision;
        gradient_abs[columns[0]] += (delta * exposure_precision).abs();
        hessian[columns[0] * total + columns[0]] += exposure_precision;
        hessian_abs[columns[0]] += exposure_precision;
        cost += 0.5 * delta * delta * exposure_precision;
        for channel in 0..2 {
            let value = nuisance[1 + channel];
            gradient[columns[1 + channel]] += value * wb_precision;
            gradient_abs[columns[1 + channel]] += (value * wb_precision).abs();
            hessian[columns[1 + channel] * total + columns[1 + channel]] += wb_precision;
            hessian_abs[columns[1 + channel]] += wb_precision;
            cost += 0.5 * value * value * wb_precision;
        }
    }

    if include_body_terms && layout.delta_free && !body.charts.is_empty() {
        let transform = body
            .transform
            .with_delta(body_state.delta, body.transform.covariance());
        let terms = chart_anchor_terms(&transform, &body.charts, &options.anchor);
        cost += terms.value;
        for (index, column) in terms.gradient.iter().enumerate() {
            gradient[layout.delta[index]] += column;
            gradient_abs[layout.delta[index]] += column.abs();
            for (other, value) in terms.hessian[index].iter().enumerate() {
                hessian[layout.delta[index] * total + layout.delta[other]] += value;
                hessian_abs[layout.delta[index]] += value.abs();
                if index != other {
                    hessian_abs[layout.delta[other]] += value.abs();
                }
            }
        }
    }

    for (local, value) in state.coefficients.iter().enumerate() {
        if local >= layout.response.len() {
            break;
        }
        let slot = layout.response[local];
        gradient[slot] += RESPONSE_PRIOR_PRECISION * value;
        gradient_abs[slot] += (RESPONSE_PRIOR_PRECISION * value).abs();
        hessian[slot * total + slot] += RESPONSE_PRIOR_PRECISION;
        hessian_abs[slot] += RESPONSE_PRIOR_PRECISION;
        cost += 0.5 * RESPONSE_PRIOR_PRECISION * value * value;
    }
    for &(row, column, precision) in response_penalty {
        let i = layout.response[row];
        let j = layout.response[column];
        let gradient_term = precision * state.coefficients[column];
        cost += 0.5 * gradient_term * state.coefficients[row];
        gradient[i] += gradient_term;
        gradient_abs[i] += gradient_term.abs();
        hessian[i * total + j] += precision;
        hessian_abs[i] += precision.abs();
    }
    for (key, columns) in &layout.firmware {
        let offset = state
            .local_firmware
            .as_ref()
            .expect("local firmware owner")
            .offsets[key];
        for (axis, &slot) in columns.iter().enumerate() {
            let sd = options.firmware_prior_sd[axis];
            let precision = 1.0 / (sd * sd);
            let value = offset[axis];
            gradient[slot] += precision * value;
            gradient_abs[slot] += (precision * value).abs();
            hessian[slot * total + slot] += precision;
            hessian_abs[slot] += precision;
            cost += 0.5 * precision * value * value;
        }
    }

    let terms = samples
        .len()
        .saturating_mul(total + 1)
        .saturating_add(total + response_penalty.len() + 1);
    let gradient_error = gradient_abs
        .iter()
        .map(|absolute| roundoff_gamma(terms) * *absolute)
        .collect();
    Ok(BodyPass {
        gradient,
        hessian,
        gradient_error,
        hessian_abs,
        hessian_terms: terms,
        cost,
        pairs,
        infeasible,
    })
}

#[allow(clippy::too_many_arguments)]
fn recipe_response_covariance(
    objective: &BodyObjective,
    body: &BodyData,
    body_state: &BodyState,
    state: &RealizationState,
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    sampling: Option<&mut Vec<f64>>,
) -> Result<Option<looklab_model::file::ResponseCovarianceEstimate>> {
    let block = &objective.blocks[0];
    if block.problem.parameter_ids.is_empty() {
        return Ok(None);
    }
    let layout = &block.layout;
    let n = layout.total;
    let realization = &body.realizations[block.realization_index];
    let mut uncertainty = BodyUncertainty {
        bread: vec![0.0; n * n],
        scores: vec![vec![0.0; n]; block.active.len()],
    };
    let precision = [[0.0; 6]; 6];
    let pass = body_pass(
        body,
        realization,
        &block.active,
        &block.problem.samples,
        &block.problem.layout,
        &block.spaces,
        &block.problem.terms,
        looks,
        firmware,
        layout,
        body_state,
        state,
        sigma,
        contributors,
        options,
        &precision,
        true,
        None,
        &block.response_penalty,
        Some(&mut uncertainty),
        None,
    )?;
    let (shared, locals) = body_floors(objective, &precision, options, None);
    let mut prior = vec![0.0; n * n];
    for (slot, value) in shared
        .into_iter()
        .chain(locals.into_iter().flatten())
        .enumerate()
    {
        prior[slot * n + slot] = value;
    }
    for &(i, j, value) in &block.response_penalty {
        prior[layout.response[i] * n + layout.response[j]] += value;
    }
    for (value, penalty) in uncertainty.bread.iter_mut().zip(&prior) {
        *value += penalty;
    }
    let mut held = vec![false; n];
    held[layout.clip] = state.clip <= CLIP_K_MIN || state.clip >= CLIP_K_MAX;
    for ((&slot, lower), value) in layout
        .response
        .iter()
        .zip(response_lower(block, body, looks))
        .zip(&state.coefficients)
    {
        held[slot] = *value <= lower;
    }
    let mut rows = BTreeMap::<usize, Vec<(usize, f64)>>::new();
    for entry in &layout.exposure_weights {
        rows.entry(entry.mode)
            .or_default()
            .push((entry.slot, entry.weight));
    }
    let scores = crate::uncertainty::clustered_scores(
        block
            .active
            .iter()
            .zip(uncertainty.scores)
            .map(|(&image, score)| (realization.images[image].image.capture_key(), score)),
    );
    if pass.infeasible {
        uncertainty.bread.fill(f64::NAN);
    }
    Ok(Some(crate::uncertainty::joint_response_covariance(
        &block.problem.parameter_ids,
        &layout.response,
        uncertainty.bread,
        &prior,
        &held,
        rows.into_values().collect(),
        &scores,
        options.fit.sandwich_correction,
        sampling,
    )))
}

fn local_indices(layout: &BodyLayout) -> Vec<usize> {
    let mut indices = Vec::new();
    if layout.delta_free {
        indices.extend(layout.delta);
    }
    if !layout.fixed {
        indices.extend(layout.xi.iter().flatten().copied());
        for pair in &layout.omega {
            indices.extend(pair.iter().flatten().copied());
        }
    }
    indices.push(layout.clip);
    for image in &layout.image {
        indices.extend(image.iter().copied());
    }
    indices.extend(layout.response.iter().copied());
    for (_, columns) in &layout.firmware {
        indices.extend(columns);
    }
    indices
}

#[allow(clippy::too_many_arguments)]
fn solve_body_step(passes: &[BodyPass], layouts: &[BodyLayout], damping: f64) -> Option<JointStep> {
    let factors = factor_body_step(passes, layouts, damping)?;
    let mut step = solve_body_step_raw(&factors, None);
    let n = exposure_constraint_count(layouts.iter());
    let modes: Vec<_> = (0..n)
        .filter(|mode| {
            layouts.iter().any(|layout| {
                layout
                    .exposure_weights
                    .iter()
                    .any(|entry| entry.mode == *mode)
            })
        })
        .collect();
    if modes.is_empty() {
        return Some(step);
    }
    let dot_constraint = |step: &JointStep, mode: usize| -> f64 {
        layouts
            .iter()
            .zip(&step.locals)
            .map(|(layout, local)| {
                layout
                    .exposure_weights
                    .iter()
                    .filter(|entry| entry.mode == mode)
                    .map(|entry| entry.weight * local[entry.slot - layout.shared_total()])
                    .sum::<f64>()
            })
            .sum()
    };
    let mut responses = Vec::with_capacity(modes.len());
    for &mode in &modes {
        let rhs: Vec<Vec<f64>> = layouts
            .iter()
            .map(|layout| {
                let mut rhs = vec![0.0; layout.total];
                for entry in &layout.exposure_weights {
                    if entry.mode == mode {
                        rhs[entry.slot] = -entry.weight;
                    }
                }
                rhs
            })
            .collect();
        responses.push(solve_body_step_raw(&factors, Some(&rhs)));
    }
    let k = modes.len();
    let mut gram = vec![0.0; k * k];
    let mut multipliers = Vec::with_capacity(k);
    for (i, &mode) in modes.iter().enumerate() {
        multipliers.push(dot_constraint(&step, mode));
        for j in 0..k {
            gram[i * k + j] = dot_constraint(&responses[j], mode);
        }
    }
    if !factor_in_place(&mut gram, k) {
        return None;
    }
    solve_in_place(&gram, k, &mut multipliers);
    step.multipliers = vec![0.0; n];
    for ((&mode, multiplier), response) in modes.iter().zip(multipliers).zip(responses) {
        step.multipliers[mode] = multiplier;
        for (value, direction) in step.shared.iter_mut().zip(response.shared) {
            *value -= multiplier * direction;
        }
        for (local, response) in step.locals.iter_mut().zip(response.locals) {
            for (value, direction) in local.iter_mut().zip(response) {
                *value -= multiplier * direction;
            }
        }
    }
    for mode in modes {
        let residual = dot_constraint(&step, mode);
        let norm: f64 = layouts
            .iter()
            .flat_map(|layout| &layout.exposure_weights)
            .filter(|entry| entry.mode == mode)
            .map(|entry| entry.weight * entry.weight)
            .sum();
        for (layout, local) in layouts.iter().zip(&mut step.locals) {
            for entry in &layout.exposure_weights {
                if entry.mode == mode {
                    local[entry.slot - layout.shared_total()] -= residual * entry.weight / norm;
                }
            }
        }
    }
    Some(step)
}

fn exposure_constraint_count<'a>(layouts: impl Iterator<Item = &'a BodyLayout>) -> usize {
    layouts
        .flat_map(|layout| &layout.exposure_weights)
        .map(|entry| entry.mode + 1)
        .max()
        .unwrap_or(0)
}

struct BodyFactors<'a> {
    shared: Vec<f64>,
    local: Vec<(&'a BodyPass, &'a BodyLayout, Vec<f64>)>,
}

fn factor_body_step<'a>(
    passes: &'a [BodyPass],
    layouts: &'a [BodyLayout],
    damping: f64,
) -> Option<BodyFactors<'a>> {
    let s = layouts.first().map_or(0, BodyLayout::shared_total);
    if layouts.iter().any(|layout| layout.shared_total() != s) {
        return None;
    }
    let mut a = vec![0.0_f64; s * s];
    let mut factored: Vec<(&BodyPass, &BodyLayout, Vec<f64>)> = Vec::with_capacity(passes.len());
    for (pass, layout) in passes.iter().zip(layouts) {
        let l = layout.local_total();
        let n = layout.total;
        let mut b = vec![0.0_f64; l * l];
        for i in 0..l {
            for j in 0..l {
                b[i * l + j] = pass.hessian[(s + i) * n + s + j];
            }
        }
        for i in 0..l {
            let diagonal = b[i * l + i].max(1e-12);
            b[i * l + i] += damping * diagonal;
        }
        if !factor_in_place(&mut b, l) {
            return None;
        }
        for i in 0..s {
            for j in 0..s {
                a[i * s + j] += pass.hessian[i * n + j];
            }
        }
        factored.push((pass, layout, b));
    }
    for i in 0..s {
        let diagonal = a[i * s + i].max(1e-12);
        a[i * s + i] += damping * diagonal;
    }
    for (pass, layout, b) in &factored {
        let l = layout.local_total();
        let n = layout.total;
        for i in 0..s {
            let mut column = vec![0.0_f64; l];
            for k in 0..l {
                column[k] = pass.hessian[i * n + s + k];
            }
            solve_in_place(b, l, &mut column);
            for j in 0..s {
                let mut value = 0.0;
                for k in 0..l {
                    value += pass.hessian[j * n + s + k] * column[k];
                }
                a[i * s + j] -= value;
            }
        }
    }
    if s > 0 && !factor_in_place(&mut a, s) {
        return None;
    }
    Some(BodyFactors {
        shared: a,
        local: factored,
    })
}

fn solve_body_step_raw(factors: &BodyFactors<'_>, gradient: Option<&[Vec<f64>]>) -> JointStep {
    let s = factors
        .local
        .first()
        .map_or(0, |(_, layout, _)| layout.shared_total());
    let mut shared = vec![0.0; s];
    for (position, (pass, layout, b)) in factors.local.iter().enumerate() {
        let gradient = gradient.map_or(pass.gradient.as_slice(), |g| &g[position]);
        let l = layout.local_total();
        let n = layout.total;
        let mut local = gradient[s..].to_vec();
        solve_in_place(b, l, &mut local);
        for i in 0..s {
            shared[i] -= gradient[i];
            let mut value = 0.0;
            for k in 0..l {
                value += pass.hessian[i * n + s + k] * local[k];
            }
            shared[i] += value;
        }
    }
    if s > 0 {
        solve_in_place(&factors.shared, s, &mut shared);
    }
    let mut locals = Vec::with_capacity(factors.local.len());
    for (position, (pass, layout, b)) in factors.local.iter().enumerate() {
        let gradient = gradient.map_or(pass.gradient.as_slice(), |g| &g[position]);
        let l = layout.local_total();
        let n = layout.total;
        let mut local = vec![0.0_f64; l];
        local.copy_from_slice(&gradient[s..]);
        for j in 0..s {
            for k in 0..l {
                local[k] += pass.hessian[j * n + s + k] * shared[j];
            }
        }
        solve_in_place(b, l, &mut local);
        for value in &mut local {
            *value = -*value;
        }
        locals.push(local);
    }
    JointStep {
        shared,
        locals,
        multipliers: Vec::new(),
    }
}

/// Quadratic-model stationarity energy of the complete joint body block.
fn body_decrement(passes: &[BodyPass], layouts: &[BodyLayout]) -> Option<f64> {
    if layouts.is_empty() {
        return Some(0.0);
    }
    let step = solve_body_step(passes, layouts, 0.0)?;
    let s = layouts[0].shared_total();
    let mut value = 0.0;
    for index in 0..s {
        let gradient: f64 = passes.iter().map(|pass| pass.gradient[index]).sum();
        value += gradient * step.shared[index];
    }
    for (position, (pass, layout)) in passes.iter().zip(layouts).enumerate() {
        for index in 0..layout.local_total() {
            value += pass.gradient[s + index] * step.locals[position][index];
        }
    }
    value.is_finite().then_some(value.abs())
}

fn apply_shared_step(
    layout: &BodyLayout,
    body_state: &mut BodyState,
    step: &[f64],
    factor: f64,
) -> bool {
    if layout.delta_free {
        let mut params = body_state.delta.params();
        for index in 0..6 {
            params[index] += factor * step[layout.delta[index]];
        }
        let Ok(delta) = Delta6::new(params) else {
            return false;
        };
        body_state.delta = delta;
    }
    for (position, id) in layout.mode_ids.iter().enumerate() {
        if let Some(index) = layout.xi[position]
            && let Some((_, value)) = body_state
                .xi
                .iter_mut()
                .find(|(candidate, _)| candidate == id)
        {
            *value += factor * step[index];
        }
    }
    for (position, id) in layout.wb_ids.iter().enumerate() {
        if let Some((_, value)) = body_state
            .omega
            .iter_mut()
            .find(|(candidate, _)| candidate == id)
        {
            for channel in 0..2 {
                if let Some(index) = layout.omega[position][channel] {
                    value[channel] += factor * step[index];
                }
            }
        }
    }
    true
}

fn apply_local_step(layout: &BodyLayout, state: &mut RealizationState, step: &[f64], factor: f64) {
    let base = layout.shared_total();
    state.clip = (state.clip + factor * step[layout.clip - base]).clamp(0.005, 0.1);
    for (position, local) in layout.response.iter().enumerate() {
        if position < state.coefficients.len() {
            let lower = layout
                .response_lower
                .get(position)
                .copied()
                .unwrap_or(f64::NEG_INFINITY);
            state.coefficients[position] =
                (state.coefficients[position] + factor * step[*local - base]).max(lower);
        }
    }
    for (key, columns) in &layout.firmware {
        let offset = state
            .local_firmware
            .as_mut()
            .expect("local firmware owner")
            .offsets
            .get_mut(key)
            .expect("local firmware coordinates");
        for (axis, &column) in columns.iter().enumerate() {
            offset[axis] += factor * step[column - base];
        }
    }
    for (position, columns) in layout.image.iter().enumerate() {
        let image = layout.active[position];
        for channel in 0..3 {
            state.nuisances[image][channel] += factor * step[columns[channel] - base];
        }
    }
}

fn ensure_modes(state: &mut BodyState, images: &[HierImage], active: &[usize]) {
    for mode in unique_modes(images, active) {
        if !state.xi.iter().any(|(candidate, _)| *candidate == mode) {
            state.xi.push((mode, 0.0));
        }
    }
    for class in unique_wb_modes(images, active) {
        if !state.omega.iter().any(|(candidate, _)| *candidate == class) {
            state.omega.push((class, [0.0; 2]));
        }
    }
}

fn reference_exposure(
    body: &BodyId,
    mode: ExposureModeId,
    gauge: &ComponentGauge,
    designated: bool,
    options: &HierOptions,
) -> bool {
    if options.capture_gauges.is_empty() {
        designated && mode == gauge.exposure_mode
    } else {
        options.capture_gauges.iter().any(|entry| matches!(entry, crate::CaptureGauge::Exposure { body: id, mode: candidate } if id == body && *candidate == mode))
    }
}

fn reference_wb(
    body: &BodyId,
    mode: WbModeClass,
    gauge: &ComponentGauge,
    designated: bool,
    options: &HierOptions,
) -> bool {
    if options.capture_gauges.is_empty() {
        designated && mode == gauge.wb_mode
    } else {
        options.capture_gauges.iter().any(|entry| matches!(entry, crate::CaptureGauge::Wb { body: id, mode: candidate } if id == body && *candidate == mode))
    }
}

fn enforce_body_gauge(
    state: &mut BodyState,
    body: &BodyId,
    gauge: &ComponentGauge,
    designated: bool,
    options: &HierOptions,
) -> bool {
    let mut changed = false;
    for (mode, value) in &mut state.xi {
        if reference_exposure(body, *mode, gauge, designated, options) {
            changed |= *value != 0.0;
            *value = 0.0;
        }
    }
    for (mode, value) in &mut state.omega {
        if reference_wb(body, *mode, gauge, designated, options) {
            changed |= *value != [0.0; 2];
            *value = [0.0; 2];
        }
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn build_body_objective(
    body: &BodyData,
    state_indices: &[usize],
    realization_states: &mut [RealizationState],
    body_state: &mut BodyState,
    gauge: &ComponentGauge,
    designated: bool,
    delta_free: bool,
    options: &HierOptions,
    include_recipe: bool,
    fixed_body: bool,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
) -> Result<BodyObjective> {
    build_body_objective_with_modes(
        body,
        state_indices,
        realization_states,
        body_state,
        gauge,
        designated,
        delta_free,
        options,
        include_recipe,
        fixed_body,
        response_lambdas,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_body_objective_with_modes(
    body: &BodyData,
    state_indices: &[usize],
    realization_states: &mut [RealizationState],
    body_state: &mut BodyState,
    gauge: &ComponentGauge,
    designated: bool,
    delta_free: bool,
    options: &HierOptions,
    include_recipe: bool,
    fixed_body: bool,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
    calibrated_modes: Option<&BodyState>,
) -> Result<BodyObjective> {
    let stage = if include_recipe {
        FitStage::Published
    } else {
        FitStage::Native
    };
    let actives: Vec<Vec<usize>> = body
        .realizations
        .iter()
        .enumerate()
        .map(|(realization_index, realization)| {
            let state = &realization_states[state_indices[realization_index]];
            realization
                .images
                .iter()
                .enumerate()
                .filter(|(index, tag)| {
                    (include_recipe || tag.image.intent == ImageIntent::Native)
                        && if include_recipe {
                            local_recipe_supported(realization, state, tag)
                        } else {
                            state
                                .local_firmware
                                .as_ref()
                                .is_none_or(|local| local.offsets.contains_key(&tag.firmware))
                        }
                        && state
                            .pinned_look_exclusions
                            .get(*index)
                            .and_then(Option::as_ref)
                            .is_none_or(|eligibility| eligibility.record.unusable.is_none())
                        && crate::problem::has_likelihood_mass(
                            &tag.image,
                            tag.image.stage_weights.body(stage),
                            &options.fit,
                        )
                })
                .map(|(index, _)| index)
                .collect()
        })
        .collect();
    let mut modes = Vec::new();
    let mut wb_modes = Vec::new();
    for (realization, active) in body.realizations.iter().zip(&actives) {
        if active.is_empty() {
            continue;
        }
        if !fixed_body {
            ensure_modes(body_state, &realization.images, active);
        }
        for index in active {
            let mode = realization.images[*index].image.exposure_mode;
            if !modes.contains(&mode)
                && calibrated_modes.is_none_or(|state| !state.xi.iter().any(|(id, _)| *id == mode))
            {
                modes.push(mode);
            }
            let wb = realization.images[*index].wb_mode;
            if !wb_modes.contains(&wb)
                && calibrated_modes.is_none_or(|state| !state.omega.iter().any(|(id, _)| *id == wb))
            {
                wb_modes.push(wb);
            }
        }
    }
    let mut blocks = Vec::new();
    let mut sample_cost = 0.0;
    for (realization_index, realization) in body.realizations.iter().enumerate() {
        let active = &actives[realization_index];
        if active.is_empty() {
            continue;
        }
        let state_index = state_indices[realization_index];
        let mut state = realization_states[state_index].clone();
        if state.nuisances.len() != realization.images.len() {
            state.nuisances = vec![[0.0; 3]; realization.images.len()];
        }
        let filtered: Vec<FitImage> = active
            .iter()
            .map(|index| {
                let image = &realization.images[*index].image;
                let mut image = image.with_weights(image.stage_weights.body(stage));
                image.exposure_hint =
                    body_state.xi(image.exposure_mode) + image.exposure_hint.clamp(-8.0, 8.0);
                image
            })
            .collect();
        let template = evidence_response(realization, state.response.as_ref(), active);
        let rows: Vec<RowModel<'_>> = active
            .iter()
            .map(|index| {
                let tag = &realization.images[*index];
                RowModel {
                    group: 0,
                    model: template.as_ref(),
                    clip_k: 0.0,
                    firmware: [0.0; 2],
                    eligible_transform: tag.image.transform,
                    eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                }
            })
            .collect();
        let mut problem = Problem::new_with_rows(&filtered, &rows, &options.fit)?;
        if state
            .pinned_look_exclusions
            .iter()
            .flatten()
            .any(|eligibility| !eligibility.rows.is_empty())
        {
            problem.retain_samples(&options.fit, |position, ordinal, _| {
                state
                    .pinned_look_exclusions
                    .get(active[position])
                    .and_then(Option::as_ref)
                    .is_none_or(|eligibility| eligibility.rows.binary_search(&ordinal).is_err())
            });
        }
        let response_count = problem.parameter_ids.len();
        let same_parameters = state
            .response
            .as_ref()
            .map(ControlResponseModel::parameter_ids)
            == template.as_ref().map(ControlResponseModel::parameter_ids);
        if !same_parameters || state.coefficients.len() != response_count {
            let mut params = Params::initial(problem.layout.clone(), problem.contributors.len());
            if let Some(model) = &template {
                fit::seed_response_params(&problem, &mut params, model);
            }
            state.coefficients = params.theta[problem.layout.response.clone()].to_vec();
        }
        state.response = template.clone();
        realization_states[state_index] = state;
        let layout = body_layout(
            active,
            &modes,
            &wb_modes,
            gauge,
            designated,
            &body.id,
            options,
            delta_free,
            fixed_body,
            response_count,
            problem.layout.total,
            if include_recipe {
                Vec::new()
            } else {
                realization_states[state_index]
                    .local_firmware
                    .as_ref()
                    .map_or_else(Vec::new, |local| local.free_keys(realization, active))
            },
        );
        sample_cost += problem.samples.len() as f64;
        let spaces: Vec<RgbSpace> = problem.images.iter().map(|image| image.space).collect();
        let response_penalty = response_lambdas
            .get(&realization.target)
            .map_or_else(Vec::new, |lambda| {
                fit::response_penalty_entries(&problem, lambda)
            });
        blocks.push(BodyBlock {
            realization_index,
            state_index,
            active: active.clone(),
            problem,
            spaces,
            layout,
            template,
            response_penalty,
        });
    }
    let native_captures = include_recipe.then(|| {
        blocks
            .iter()
            .flat_map(|block| {
                let realization = &body.realizations[block.realization_index];
                block.active.iter().map(|&index| &realization.images[index])
            })
            .filter(|tag| tag.image.intent == ImageIntent::Native)
            .filter_map(|tag| tag.image.capture_key())
            .collect::<BTreeSet<_>>()
    });
    let mut capture_rows = BTreeMap::<
        (Option<usize>, crate::types::CaptureKey),
        Vec<(usize, usize, [usize; 3])>,
    >::new();
    for (block_index, block) in blocks.iter().enumerate() {
        let realization = &body.realizations[block.realization_index];
        for (&original, &slots) in block.active.iter().zip(&block.layout.image) {
            if let Some(key) = realization.images[original].image.capture_key() {
                let owner = native_captures
                    .as_ref()
                    .filter(|native| !native.contains(&key))
                    .map(|_| block_index);
                capture_rows
                    .entry((owner, key))
                    .or_default()
                    .push((block_index, original, slots));
            }
        }
    }
    for rows in capture_rows.values() {
        let weight = 1.0 / rows.len() as f64;
        for &(block, image, _) in rows {
            let position = blocks[block]
                .active
                .iter()
                .position(|&original| original == image)
                .expect("active image");
            blocks[block].layout.capture_prior_weights[position] = weight;
        }
    }
    for (mode_index, mode) in modes.iter().enumerate() {
        if blocks.first().is_none_or(|block| {
            block.layout.fixed
                || (options.capture_gauges.is_empty()
                    && block.layout.xi.get(mode_index).is_none_or(Option::is_none))
        }) {
            continue;
        }
        let mut images = Vec::new();
        for (block_index, block) in blocks.iter().enumerate() {
            let realization = &body.realizations[block.realization_index];
            for (&original, slots) in block.active.iter().zip(&block.layout.image) {
                let image = &realization.images[original].image;
                if image
                    .capture_id
                    .is_some_and(|id| options.pinned_captures.iter().any(|pin| pin.id == id))
                {
                    continue;
                }
                if image.exposure_mode == *mode {
                    images.push((
                        block_index,
                        slots[0],
                        original,
                        image.capture_key(),
                        image.exposure_hint.clamp(-8.0, 8.0),
                    ));
                }
            }
        }
        let weights = fit::capture_weights(images.iter().map(|entry| entry.3));
        for ((block, slot, image, _, hint), weight) in images.into_iter().zip(weights) {
            blocks[block]
                .layout
                .exposure_weights
                .push(BodyExposureWeight {
                    mode: mode_index,
                    slot,
                    image,
                    weight,
                    target: weight * hint,
                });
        }
    }
    for (class_index, class) in wb_modes.iter().enumerate() {
        for channel in 0..2 {
            if blocks.first().is_none_or(|block| {
                block.layout.fixed
                    || (options.capture_gauges.is_empty()
                        && block
                            .layout
                            .omega
                            .get(class_index)
                            .is_none_or(|pair| pair[channel].is_none()))
            }) {
                continue;
            }
            let mut images = Vec::new();
            for (block_index, block) in blocks.iter().enumerate() {
                let realization = &body.realizations[block.realization_index];
                for (&original, slots) in block.active.iter().zip(&block.layout.image) {
                    let tag = &realization.images[original];
                    if tag.wb_mode == *class
                        && !tag.image.capture_id.is_some_and(|id| {
                            options.pinned_captures.iter().any(|pin| pin.id == id)
                        })
                    {
                        images.push((
                            block_index,
                            slots[channel + 1],
                            original,
                            tag.image.capture_key(),
                        ));
                    }
                }
            }
            let weights = fit::capture_weights(images.iter().map(|entry| entry.3));
            for ((block, slot, image, _), weight) in images.into_iter().zip(weights) {
                blocks[block]
                    .layout
                    .exposure_weights
                    .push(BodyExposureWeight {
                        mode: modes.len() + 2 * class_index + channel,
                        slot,
                        image,
                        weight,
                        target: 0.0,
                    });
            }
        }
    }
    if !options.pinned_native_exposures.is_empty() {
        let mut families = BTreeMap::new();
        let pinned_by_row: BTreeMap<_, _> = options
            .pinned_native_exposures
            .iter()
            .map(|entry| {
                (
                    (&entry.target, &entry.realization, entry.image_index),
                    entry,
                )
            })
            .collect();
        for (block_index, block) in blocks.iter().enumerate() {
            let realization = &body.realizations[block.realization_index];
            for (&image, slots) in block.active.iter().zip(&block.layout.image) {
                if realization.images[image].image.intent != ImageIntent::Native {
                    continue;
                }
                if let Some(pinned) =
                    pinned_by_row.get(&(&realization.target, &realization.id, image))
                {
                    families
                        .entry(&realization.target)
                        .or_insert_with(Vec::new)
                        .push((
                            block_index,
                            BodyExposureWeight {
                                mode: 0,
                                slot: slots[0],
                                image,
                                weight: pinned.weight,
                                target: pinned.weight * pinned.exposure,
                            },
                        ));
                }
            }
        }
        for (index, entries) in families.into_values().enumerate() {
            for (block, mut entry) in entries {
                entry.mode = modes.len() + 2 * wb_modes.len() + index;
                blocks[block].layout.exposure_weights.push(entry);
            }
        }
        orthogonalize_body_exposure(&mut blocks)?;
    }
    let mut mode = exposure_constraint_count(blocks.iter().map(|block| &block.layout));
    for ((_, key), rows) in capture_rows {
        let pin = match key {
            crate::types::CaptureKey::Stored(id) => {
                options.pinned_captures.iter().find(|pin| pin.id == id)
            }
            crate::types::CaptureKey::LocalGroup(_) => None,
        };
        if let Some(pin) = pin {
            for &(block, image, slots) in &rows {
                for (channel, target) in [pin.exposure, pin.wb_log_r, pin.wb_log_b]
                    .into_iter()
                    .enumerate()
                {
                    blocks[block]
                        .layout
                        .exposure_weights
                        .push(BodyExposureWeight {
                            mode,
                            slot: slots[channel],
                            image,
                            weight: 1.0,
                            target,
                        });
                    mode += 1;
                }
            }
        } else if let Some(&(anchor_block, anchor_image, anchor_slots)) = rows.first() {
            for &(block, image, slots) in &rows[1..] {
                for channel in 0..3 {
                    blocks[anchor_block]
                        .layout
                        .exposure_weights
                        .push(BodyExposureWeight {
                            mode,
                            slot: anchor_slots[channel],
                            image: anchor_image,
                            weight: -1.0,
                            target: 0.0,
                        });
                    blocks[block]
                        .layout
                        .exposure_weights
                        .push(BodyExposureWeight {
                            mode,
                            slot: slots[channel],
                            image,
                            weight: 1.0,
                            target: 0.0,
                        });
                    mode += 1;
                }
            }
        }
    }
    orthogonalize_body_exposure(&mut blocks)?;
    let shared_total = blocks
        .first()
        .map_or(0, |block| block.layout.shared_total());
    Ok(BodyObjective {
        blocks,
        shared_total,
        sample_cost,
    })
}

fn orthogonalize_body_exposure(blocks: &mut [BodyBlock]) -> Result<()> {
    let count = exposure_constraint_count(blocks.iter().map(|block| &block.layout));
    let mut rows = vec![(BTreeMap::<(usize, usize, usize), f64>::new(), 0.0); count];
    for (block, data) in blocks.iter_mut().enumerate() {
        for entry in data.layout.exposure_weights.drain(..) {
            let row = &mut rows[entry.mode];
            *row.0.entry((block, entry.slot, entry.image)).or_default() += entry.weight;
            row.1 += entry.target;
        }
    }
    let mut basis = Vec::<(BTreeMap<(usize, usize, usize), f64>, f64)>::new();
    for (mut row, mut target) in rows {
        let scale = libm::sqrt(row.values().map(|value| value * value).sum());
        if scale == 0.0 {
            continue;
        }
        for _ in 0..2 {
            for (other, other_target) in &basis {
                let along: f64 = other
                    .iter()
                    .map(|(key, value)| value * row.get(key).copied().unwrap_or_default())
                    .sum();
                for (&key, &value) in other {
                    *row.entry(key).or_default() -= along * value;
                }
                target -= along * other_target;
            }
        }
        let norm = libm::sqrt(row.values().map(|value| value * value).sum());
        if norm <= 1e-12 * scale {
            if target.abs() > 1e-10 * scale {
                return Err(FitError::Hierarchy(
                    "inconsistent pinned exposure constraints".into(),
                ));
            }
            continue;
        }
        row.retain(|_, value| *value != 0.0);
        for value in row.values_mut() {
            *value /= norm;
        }
        basis.push((row, target / norm));
    }
    for (mode, (row, target)) in basis.into_iter().enumerate() {
        for (index, ((block, slot, image), weight)) in row.into_iter().enumerate() {
            blocks[block]
                .layout
                .exposure_weights
                .push(BodyExposureWeight {
                    mode,
                    slot,
                    image,
                    weight,
                    target: if index == 0 { target } else { 0.0 },
                });
        }
    }
    Ok(())
}

fn pin_native_exposures(
    input: &HierInput,
    indices: &[Vec<usize>],
    states: &[RealizationState],
    options: &FitOptions,
) -> Vec<PinnedNativeExposure> {
    let mut families: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (body, body_indices) in input.bodies.iter().zip(indices) {
        for (realization, &slot) in body.realizations.iter().zip(body_indices) {
            if !input.families.iter().any(|family| {
                family.target == realization.target && matches!(family.mode, FamilyMode::Fit)
            }) {
                continue;
            }
            for (image_index, tag) in realization.images.iter().enumerate() {
                if scoped::has_native_mass(tag, options) {
                    families.entry(&realization.target).or_default().push((
                        realization,
                        image_index,
                        tag.image.capture_key(),
                        states[slot].nuisances[image_index][0],
                    ));
                }
            }
        }
    }
    let mut result = Vec::new();
    for entries in families.into_values() {
        let weights = fit::capture_weights(entries.iter().map(|entry| entry.2));
        for ((realization, image_index, _, exposure), weight) in entries.into_iter().zip(weights) {
            result.push(PinnedNativeExposure {
                target: realization.target.clone(),
                realization: realization.id.clone(),
                image_index,
                weight,
                exposure,
            });
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn body_pass_objective<'a>(
    objective: &BodyObjective,
    body: &BodyData,
    body_state: &BodyState,
    states: impl Fn(usize) -> &'a RealizationState,
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    precision: &[[f64; 6]; 6],
    fixed_body: bool,
    gauge: Option<&DeltaGaugeTerm>,
) -> Result<Vec<BodyPass>> {
    let mut passes = Vec::with_capacity(objective.blocks.len());
    for (index, block) in objective.blocks.iter().enumerate() {
        let realization = &body.realizations[block.realization_index];
        let state = states(block.state_index);
        let mut pass = body_pass(
            body,
            realization,
            &block.active,
            &block.problem.samples,
            &block.problem.layout,
            &block.spaces,
            &block.problem.terms,
            looks,
            firmware,
            &block.layout,
            body_state,
            state,
            sigma,
            contributors,
            options,
            precision,
            index == 0 && !fixed_body,
            gauge,
            &block.response_penalty,
            None,
            None,
        )?;
        let lower = response_lower(block, body, looks);
        let total = block.layout.total;
        for ((slot, bound), value) in block
            .layout
            .response
            .iter()
            .zip(&lower)
            .zip(&state.coefficients)
        {
            let bound = Bound {
                lower: *bound,
                upper: f64::INFINITY,
            };
            hold_body_bound(&mut pass, *slot, *value, bound, total);
        }
        let clip = Bound {
            lower: CLIP_K_MIN,
            upper: CLIP_K_MAX,
        };
        hold_body_bound(&mut pass, block.layout.clip, state.clip, clip, total);
        passes.push(pass);
    }
    Ok(passes)
}

fn hold_body_bound(pass: &mut BodyPass, slot: usize, value: f64, bound: Bound, total: usize) {
    let gradient = pass.gradient[slot];
    if bound.binds(value, gradient) && gradient.abs() > pass.gradient_error[slot] {
        hold_body_coordinate(pass, slot, total);
    }
}

/// Removes a coordinate held on its bound from the body step and certificate.
fn hold_body_coordinate(pass: &mut BodyPass, slot: usize, total: usize) {
    pass.gradient[slot] = 0.0;
    pass.gradient_error[slot] = 0.0;
    pass.hessian_abs[slot] = 0.0;
    for other in 0..total {
        if other != slot {
            pass.hessian[slot * total + other] = 0.0;
            pass.hessian[other * total + slot] = 0.0;
        }
    }
}

/// Lower bound of each response coordinate of `block`. θ_L is fixed in the body block, so
/// the realized increment `β_k + D ≥ 0` of a tone feature that moves `β_k` is the box
/// `D ≥ −β_k` (docs/02 §4.1).
fn response_lower(block: &BodyBlock, body: &BodyData, looks: &BTreeMap<LookId, Look>) -> Vec<f64> {
    let betas = looks
        .get(&body.realizations[block.realization_index].target.family)
        .and_then(|look| look.tone.betas());
    block
        .problem
        .parameter_ids
        .iter()
        .map(|id| {
            let beta = (id.component == looklab_model::realization::ResponseComponent::Tone)
                .then(|| looklab_model::realization::tone_feature(id.feature).beta)
                .flatten();
            match (beta, betas) {
                (Some(k), Some(betas)) => -betas[k],
                _ => f64::NEG_INFINITY,
            }
        })
        .collect()
}

fn step_factor(step: &JointStep) -> f64 {
    let mut largest = step.shared.iter().fold(0.0_f64, |acc, value| {
        if value.is_finite() {
            acc.max(value.abs())
        } else {
            acc
        }
    });
    for local in &step.locals {
        largest = local.iter().fold(largest, |acc, value| {
            if value.is_finite() {
                acc.max(value.abs())
            } else {
                acc
            }
        });
    }
    if largest > 2.0 { 2.0 / largest } else { 1.0 }
}

#[derive(Clone, Copy, Default)]
struct BodyExposureMoment {
    sum: f64,
    squared_weight: f64,
    total_weight: f64,
}

fn body_exposure_moments(
    objective: &BodyObjective,
    states: &[RealizationState],
) -> Vec<BodyExposureMoment> {
    let n = exposure_constraint_count(objective.blocks.iter().map(|block| &block.layout));
    let mut moments = vec![BodyExposureMoment::default(); n];
    for block in &objective.blocks {
        let state = &states[block.state_index];
        for &BodyExposureWeight {
            mode,
            slot,
            image: index,
            weight,
            target,
        } in &block.layout.exposure_weights
        {
            let position = block
                .active
                .iter()
                .position(|&original| original == index)
                .expect("active nuisance");
            let channel = slot - block.layout.image[position][0];
            let value = state.nuisances[index][channel];
            let moment = &mut moments[mode];
            moment.sum += weight * value - target;
            moment.squared_weight += weight * weight;
            moment.total_weight += weight.abs();
        }
    }
    moments
}

fn body_exposure_feasible(objective: &BodyObjective, states: &[RealizationState]) -> bool {
    body_exposure_moments(objective, states)
        .iter()
        .all(|moment| moment.sum.abs() <= 1e-10 * moment.total_weight)
}

fn project_body_exposure(objective: &BodyObjective, states: &mut [RealizationState]) {
    let moments = body_exposure_moments(objective, states);
    for block in &objective.blocks {
        let state = &mut states[block.state_index];
        for &BodyExposureWeight {
            mode,
            slot,
            image,
            weight,
            ..
        } in &block.layout.exposure_weights
        {
            let moment = moments[mode];
            let position = block
                .active
                .iter()
                .position(|&original| original == image)
                .expect("active nuisance");
            let channel = slot - block.layout.image[position][0];
            state.nuisances[image][channel] -= weight * moment.sum / moment.squared_weight;
        }
    }
}

#[derive(Clone, Copy)]
enum BodyHandoff {
    Project,
    Preserve,
}

struct RealizationHandoff {
    clip: f64,
    nuisances: Vec<[f64; 3]>,
    response: BTreeMap<looklab_model::realization::ResponseParamId, f64>,
}

impl RealizationHandoff {
    fn capture(state: &RealizationState) -> Self {
        let response = state
            .response
            .as_ref()
            .map(|model| {
                model
                    .parameter_ids()
                    .into_iter()
                    .map(|id| {
                        let value = fit::model_value(model, &id);
                        (id, value)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            clip: state.clip,
            nuisances: state.nuisances.clone(),
            response,
        }
    }
}

fn handoff_shift(before: f64, after: f64, coordinate: impl FnOnce() -> String) -> Result<f64> {
    let shift = (after - before).abs();
    if shift <= 128.0 * f64::EPSILON * before.abs().max(after.abs()).max(1.0) {
        Ok(shift)
    } else {
        Err(FitError::Hierarchy(format!(
            "family Look handoff changed {}: {before} to {after}",
            coordinate()
        )))
    }
}

fn verify_family_handoff(
    body: &BodyData,
    before_body: &BodyState,
    after_body: &BodyState,
    mut before: Vec<RealizationHandoff>,
    states: &[RealizationState],
    objective: &BodyObjective,
) -> Result<()> {
    if before_body.delta != after_body.delta {
        return Err(FitError::Hierarchy(
            "family Look handoff changed body delta".into(),
        ));
    }
    let mut exposure_shift = 0.0_f64;
    let mut wb_shift = 0.0_f64;
    let mut clip_shift = 0.0_f64;
    let mut response_shift = 0.0_f64;
    let mut mode_shift = 0.0_f64;
    for block in &objective.blocks {
        let realization = &body.realizations[block.realization_index];
        let old = &mut before[block.realization_index];
        let state = &states[block.state_index];
        if old.nuisances.len() != state.nuisances.len() {
            return Err(FitError::Hierarchy(
                "family Look handoff changed capture count".into(),
            ));
        }
        clip_shift = clip_shift.max(handoff_shift(old.clip, state.clip, || {
            format!("{:?} clip", realization.id)
        })?);
        for (image, (old, new)) in old.nuisances.iter().zip(&state.nuisances).enumerate() {
            for (channel, name) in ["exposure", "WB R", "WB B"].into_iter().enumerate() {
                let shift = handoff_shift(old[channel], new[channel], || {
                    format!("{:?} image {image} {name}", realization.id)
                })?;
                if channel == 0 {
                    exposure_shift = exposure_shift.max(shift);
                } else {
                    wb_shift = wb_shift.max(shift);
                }
            }
            let tag = &realization.images[image];
            let mode = tag.image.exposure_mode;
            mode_shift = mode_shift.max(handoff_shift(
                before_body.xi(mode),
                after_body.xi(mode),
                || format!("exposure mode {mode:?}"),
            )?);
            let class = tag.wb_mode;
            for (channel, (old, new)) in before_body
                .omega(class)
                .into_iter()
                .zip(after_body.omega(class))
                .enumerate()
            {
                mode_shift = mode_shift.max(handoff_shift(old, new, || {
                    format!("WB mode {class:?} channel {channel}")
                })?);
            }
        }
        for (id, &new) in block.problem.parameter_ids.iter().zip(&state.coefficients) {
            let old = old.response.remove(id).unwrap_or(0.0);
            response_shift = response_shift.max(handoff_shift(old, new, || {
                format!("{:?} response {id:?}", realization.id)
            })?);
        }
        for (id, old) in &old.response {
            response_shift = response_shift.max(handoff_shift(*old, 0.0, || {
                format!("{:?} response {id:?}", realization.id)
            })?);
        }
    }
    tracing::info!(
        body = body.id.as_str(),
        exposure_shift,
        wb_shift,
        response_shift,
        clip_shift,
        mode_shift,
        "family Look body handoff"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fit_body(
    body: &BodyData,
    state_indices: &[usize],
    realization_states: &mut [RealizationState],
    body_state: &mut BodyState,
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    gauge: &ComponentGauge,
    designated: bool,
    delta_free: bool,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    include_recipe: bool,
    handoff: BodyHandoff,
    remaining: &mut f64,
    delta_gauge: Option<&DeltaGaugeTerm>,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
) -> Result<BodyOutcome> {
    fit_body_with_modes(
        body,
        state_indices,
        realization_states,
        body_state,
        looks,
        firmware,
        gauge,
        designated,
        delta_free,
        sigma,
        contributors,
        options,
        include_recipe,
        handoff,
        remaining,
        delta_gauge,
        response_lambdas,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn fit_body_with_modes(
    body: &BodyData,
    state_indices: &[usize],
    realization_states: &mut [RealizationState],
    body_state: &mut BodyState,
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    gauge: &ComponentGauge,
    designated: bool,
    delta_free: bool,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    include_recipe: bool,
    handoff: BodyHandoff,
    remaining: &mut f64,
    delta_gauge: Option<&DeltaGaugeTerm>,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
    calibrated_modes: Option<&BodyState>,
) -> Result<BodyOutcome> {
    let fixed_body = (options.body_pin.fixed() || include_recipe) && calibrated_modes.is_none();
    let handoff = matches!(handoff, BodyHandoff::Preserve).then(|| {
        (
            body_state.clone(),
            state_indices
                .iter()
                .map(|&index| RealizationHandoff::capture(&realization_states[index]))
                .collect(),
        )
    });
    if include_recipe {
        for (index, realization) in body.realizations.iter().enumerate() {
            realization_states[state_indices[index]]
                .pinned_look_exclusions
                .resize_with(realization.images.len(), || None);
        }
    }
    let mut pairs = vec![Vec::new(); contributors.len()];
    let mut evaluations = 0usize;
    let precision = if fixed_body || calibrated_modes.is_some() {
        [[0.0; 6]; 6]
    } else {
        body.transform
            .covariance()
            .precision()
            .map_err(|error| FitError::Hierarchy(format!("delta prior: {error}")))?
    };
    let starting_modes = (body_state.xi.len(), body_state.omega.len());
    let mut objective = build_body_objective_with_modes(
        body,
        state_indices,
        realization_states,
        body_state,
        gauge,
        designated,
        delta_free,
        options,
        include_recipe,
        fixed_body,
        response_lambdas,
        calibrated_modes,
    )?;
    for block in &mut objective.blocks {
        let lower = response_lower(block, body, looks);
        let state = &mut realization_states[block.state_index];
        for (value, lower) in state.coefficients.iter_mut().zip(&lower) {
            *value = value.max(*lower);
        }
        block.layout.response_lower = lower;
    }
    if objective.blocks.is_empty() {
        return Ok(BodyOutcome {
            pairs,
            evaluations,
            decrement: Some(0.0),
            status: BodyStatus::Complete,
            plateau: true,
            progressed: false,
        });
    }
    project_body_exposure(&objective, realization_states);
    if let Some((before_body, before)) = handoff {
        verify_family_handoff(
            body,
            &before_body,
            body_state,
            before,
            realization_states,
            &objective,
        )?;
    }
    let screened = screen_pinned_body_rows(
        &objective,
        body,
        body_state,
        realization_states,
        looks,
        firmware,
    )?;
    if screened {
        body_state.xi.truncate(starting_modes.0);
        body_state.omega.truncate(starting_modes.1);
        objective = build_body_objective_with_modes(
            body,
            state_indices,
            realization_states,
            body_state,
            gauge,
            designated,
            delta_free,
            options,
            include_recipe,
            fixed_body,
            response_lambdas,
            calibrated_modes,
        )?;
        for block in &mut objective.blocks {
            let lower = response_lower(block, body, looks);
            let state = &mut realization_states[block.state_index];
            for (value, lower) in state.coefficients.iter_mut().zip(&lower) {
                *value = value.max(*lower);
            }
            block.layout.response_lower = lower;
        }
        if objective.blocks.is_empty() {
            return Ok(BodyOutcome {
                pairs,
                evaluations,
                decrement: None,
                status: BodyStatus::Complete,
                plateau: true,
                progressed: false,
            });
        }
        project_body_exposure(&objective, realization_states);
    }
    if include_recipe
        && body
            .realizations
            .iter()
            .zip(state_indices)
            .any(|(realization, slot)| recipe_not_fitted(realization, &realization_states[*slot]))
        && body
            .realizations
            .iter()
            .zip(state_indices)
            .all(|(realization, slot)| {
                !realization
                    .images
                    .iter()
                    .any(|image| image.image.intent == ImageIntent::Recipe)
                    || recipe_not_fitted(realization, &realization_states[*slot])
            })
    {
        return Ok(BodyOutcome {
            pairs,
            evaluations,
            decrement: None,
            status: BodyStatus::Complete,
            plateau: true,
            progressed: false,
        });
    }
    let layouts: Vec<BodyLayout> = objective
        .blocks
        .iter()
        .map(|block| block.layout.clone())
        .collect();
    let samples = objective.sample_cost;
    if *remaining < samples {
        return Ok(BodyOutcome {
            pairs,
            evaluations,
            decrement: None,
            status: BodyStatus::WorkLimit,
            plateau: false,
            progressed: false,
        });
    }
    *remaining -= samples;
    let mut passes = body_pass_objective(
        &objective,
        body,
        body_state,
        |index| &realization_states[index],
        looks,
        firmware,
        sigma,
        contributors,
        options,
        &precision,
        fixed_body,
        delta_gauge,
    )?;
    evaluations += 1;
    if passes.iter().any(|pass| pass.infeasible) {
        return Ok(BodyOutcome {
            pairs,
            evaluations,
            decrement: None,
            status: BodyStatus::Infeasible,
            plateau: false,
            progressed: false,
        });
    }
    let mut cost: f64 = passes.iter().map(|pass| pass.cost).sum();
    let initial_cost = cost;
    let mut recent = vec![cost];
    let mut damping = 1e-3_f64;
    let mut exhausted = false;
    let mut trial_slot = vec![usize::MAX; realization_states.len()];
    for (position, block) in objective.blocks.iter().enumerate() {
        trial_slot[block.state_index] = position;
    }
    for _ in 0..options.body_iterations.max(1) {
        let Some(step) = solve_body_step(&passes, &layouts, damping) else {
            damping = (damping * 10.0).min(1e6);
            if damping >= 1e6 {
                break;
            }
            continue;
        };
        let factor = step_factor(&step);
        let mut trial_body = body_state.clone();
        let mut trial_states: Vec<RealizationState> = objective
            .blocks
            .iter()
            .map(|block| realization_states[block.state_index].clone())
            .collect();
        if !fixed_body && !apply_shared_step(&layouts[0], &mut trial_body, &step.shared, factor) {
            damping = (damping * 10.0).min(1e6);
            continue;
        }
        for (position, (block, local)) in objective.blocks.iter().zip(&step.locals).enumerate() {
            apply_local_step(&block.layout, &mut trial_states[position], local, factor);
        }
        if *remaining < samples {
            exhausted = true;
            break;
        }
        *remaining -= samples;
        let trial_passes = body_pass_objective(
            &objective,
            body,
            &trial_body,
            |index| {
                let slot = trial_slot[index];
                if slot == usize::MAX {
                    &realization_states[index]
                } else {
                    &trial_states[slot]
                }
            },
            looks,
            firmware,
            sigma,
            contributors,
            options,
            &precision,
            fixed_body,
            delta_gauge,
        )?;
        evaluations += 1;
        let trial_cost: f64 = trial_passes.iter().map(|pass| pass.cost).sum();
        let trial_feasible = trial_passes.iter().all(|pass| !pass.infeasible);
        if trial_feasible && trial_cost <= cost + 1e-12 {
            *body_state = trial_body;
            for (block, state) in objective.blocks.iter().zip(trial_states) {
                realization_states[block.state_index] = state;
            }
            passes = trial_passes;
            cost = trial_cost;
            recent.push(cost);
            if recent.len() > crate::types::PLATEAU_SAMPLES {
                recent.remove(0);
            }
            damping = (damping * 0.4).max(1e-9);
            if fit::converged(&recent) {
                break;
            }
        } else {
            damping = (damping * 10.0).min(1e6);
            if damping >= 1e6 {
                break;
            }
        }
    }
    let decrement = body_decrement(&passes, &layouts);
    let plateau = fit::converged(&recent)
        || decrement.is_some_and(|value| value <= fit::STATIONARY_DECREMENT_NATS);
    for block in &objective.blocks {
        realization_states[block.state_index].damping = damping;
        if let Some(template) = &block.template {
            let state = &realization_states[block.state_index];
            let mut params = Params::initial(
                block.problem.layout.clone(),
                block.problem.contributors.len(),
            );
            for (index, value) in state.coefficients.iter().enumerate() {
                params.theta[block.problem.layout.response.start + index] = *value;
            }
            let response = fit::build_control_response(
                template.clone(),
                &block.problem,
                &params,
                block.problem.parameter_ids.clone(),
                None,
            )
            .model;
            realization_states[block.state_index].response = Some(response);
        }
    }
    for pass in passes {
        merge_noise_rows(&mut pairs, pass.pairs);
    }
    Ok(BodyOutcome {
        pairs,
        evaluations,
        decrement,
        status: if exhausted {
            BodyStatus::WorkLimit
        } else {
            BodyStatus::Complete
        },
        plateau,
        progressed: cost_improved(initial_cost, cost),
    })
}

struct RecipeStage {
    decrement: Option<f64>,
    exhausted: bool,
    infeasible: bool,
}

fn larger_decrement(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        _ => None,
    }
}

/// Fits recipe realization parameters with the native shared body calibration pinned.
#[allow(clippy::too_many_arguments)]
fn fit_recipe_stage(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    realization_states: &mut [RealizationState],
    body_states: &mut [BodyState],
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    sigma: &mut [f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    remaining: &mut f64,
    evaluations: &mut usize,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
    mut profiled_noise: Option<&mut BTreeSet<ContributorId>>,
) -> Result<RecipeStage> {
    let mut decrement = None;
    for sweep in 0..options.fit.max_sweeps.max(1) {
        if crate::fit::fit_diag() {
            eprintln!("hier recipe pass {sweep} components {}", groups.len());
        }
        let mut pass = Some(0.0);
        let mut noise_rows = profiled_noise
            .as_ref()
            .map(|_| vec![Vec::new(); contributors.len()]);
        for (component, members) in groups.iter().enumerate() {
            let gauge = &gauges[component];
            for index in members {
                let outcome = fit_body(
                    &input.bodies[*index],
                    &state_indices[*index],
                    realization_states,
                    &mut body_states[*index],
                    looks,
                    firmware,
                    gauge,
                    designated[*index],
                    false,
                    sigma,
                    contributors,
                    options,
                    true,
                    BodyHandoff::Project,
                    remaining,
                    None,
                    response_lambdas,
                )?;
                tracing::info!(
                    component,
                    body = input.bodies[*index].id.as_str(),
                    stage = "recipe",
                    status = ?outcome.status,
                    evaluations = outcome.evaluations,
                    "body block fitted"
                );
                *evaluations += outcome.evaluations;
                match outcome.status {
                    BodyStatus::WorkLimit => {
                        return Ok(RecipeStage {
                            decrement: pass,
                            exhausted: true,
                            infeasible: false,
                        });
                    }
                    BodyStatus::Infeasible => {
                        return Ok(RecipeStage {
                            decrement: None,
                            exhausted: false,
                            infeasible: true,
                        });
                    }
                    BodyStatus::Complete => {}
                }
                pass = larger_decrement(pass, outcome.decrement);
                if let Some(rows) = &mut noise_rows {
                    merge_noise_rows(rows, outcome.pairs);
                }
            }
        }
        decrement = pass;
        if all_recipe_captures_unusable(input, realization_states) {
            break;
        }
        if let (Some(rows), Some(profiled)) = (&noise_rows, &mut profiled_noise) {
            profiled.extend(profiled_ids(contributors, rows));
            update_sigma(sigma, rows, &options.fit);
        }
        let report = certify_bodies(
            input,
            state_indices,
            body_states,
            realization_states,
            looks,
            firmware,
            groups,
            gauges,
            designated,
            sigma,
            contributors,
            options,
            true,
            remaining,
            response_lambdas,
        );
        if report.certificate.is_certified_stationary() {
            break;
        }
    }
    Ok(RecipeStage {
        decrement,
        exhausted: false,
        infeasible: false,
    })
}

/// A diagonal Loewner lower bound on the six-parameter `Δ` prior precision.
fn delta_floor(precision: &[[f64; 6]; 6]) -> f64 {
    let mut floor = f64::INFINITY;
    for (row, values) in precision.iter().enumerate() {
        let mut bound = values[row];
        for (column, value) in values.iter().enumerate() {
            if column != row {
                bound -= value.abs();
            }
        }
        floor = floor.min(bound);
    }
    floor.max(0.0)
}

fn body_floors(
    objective: &BodyObjective,
    precision: &[[f64; 6]; 6],
    options: &HierOptions,
    gauge: Option<&DeltaGaugeTerm>,
) -> (Vec<f64>, Vec<Vec<f64>>) {
    let s = objective.shared_total;
    let mut shared = vec![0.0_f64; s];
    if objective.blocks[0].layout.delta_free {
        let mut delta = delta_floor(precision);
        if let Some(gauge) = gauge {
            let weight = gauge.weights[gauge.body];
            delta += gauge.precision * weight * weight;
        }
        for value in &mut shared[..6] {
            *value = delta;
        }
    }
    let layout = &objective.blocks[0].layout;
    for index in layout.xi.iter().flatten() {
        shared[*index] =
            1.0 / (options.fit.exposure_mode_prior_sd * options.fit.exposure_mode_prior_sd);
    }
    for pair in &layout.omega {
        for index in pair.iter().flatten() {
            shared[*index] =
                1.0 / (options.fit.body_wb_prior_sd.0 * options.fit.body_wb_prior_sd.0);
        }
    }
    let exposure = 1.0 / (options.fit.exposure_prior_sd * options.fit.exposure_prior_sd);
    let wb = 1.0 / (options.fit.capture_wb_prior_sd.0 * options.fit.capture_wb_prior_sd.0);
    let (_, clip_sd) = options.fit.clip_prior;
    let locals = objective
        .blocks
        .iter()
        .map(|block| {
            let mut floor = vec![0.0_f64; block.layout.local_total()];
            floor[block.layout.clip - s] = 1.0 / (clip_sd * clip_sd);
            for (columns, &weight) in block
                .layout
                .image
                .iter()
                .zip(&block.layout.capture_prior_weights)
            {
                floor[columns[0] - s] = exposure * weight;
                floor[columns[1] - s] = wb * weight;
                floor[columns[2] - s] = wb * weight;
            }
            for index in &block.layout.response {
                floor[*index - s] = RESPONSE_PRIOR_PRECISION;
            }
            for (_, columns) in &block.layout.firmware {
                for (axis, &slot) in columns.iter().enumerate() {
                    let sd = options.firmware_prior_sd[axis];
                    floor[slot - s] = 1.0 / (sd * sd);
                }
            }
            floor
        })
        .collect();
    (shared, locals)
}

fn certificate_work(dim: usize, gradient: f64, residual: &[f64]) -> CertificateWork {
    let residual = residual
        .iter()
        .fold(0.0_f64, |acc, value| acc.max(value.abs()));
    CertificateWork {
        iterations: 0,
        relative_residual: Some(residual / gradient.max(1.0)),
        dim,
        residual_coordinates: 0,
    }
}

/// Forward relative error bound for `terms` sequential floating-point operations.
fn roundoff_gamma(terms: usize) -> f64 {
    let product = terms as f64 * (f64::EPSILON / 2.0);
    if product >= 1.0 {
        f64::INFINITY
    } else {
        product / (1.0 - product)
    }
}

/// Stationarity interval of the complete joint body block at one accepted state.
fn certify_body_pass(
    passes: &[BodyPass],
    layouts: &[BodyLayout],
    floors_shared: &[f64],
    floors_local: &[Vec<f64>],
) -> StationarityReport {
    let report = |certificate: StationarityCertificate,
                  work: Option<CertificateWork>,
                  bounds: Option<StationarityBounds>| StationarityReport {
        origin: CertificateOrigin::PostFitRecertification,
        certificate,
        work,
        bounds,
    };
    let Some(step) = solve_body_step(passes, layouts, 0.0) else {
        return report(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::Factorization,
            },
            None,
            None,
        );
    };
    let s = layouts[0].shared_total();
    let mut delta_inf = step
        .shared
        .iter()
        .fold(0.0_f64, |acc, value| acc.max(value.abs()));
    for local in &step.locals {
        delta_inf = local
            .iter()
            .fold(delta_inf, |acc, value| acc.max(value.abs()));
    }
    let mut residual = Vec::new();
    let mut correction = 0.0;
    let mut first = 0.0;
    let mut quadratic = 0.0;
    let mut energy_scale = 0.0;
    let mut first_order_error = 0.0;
    let mut floor_min = f64::INFINITY;
    let mut gradient = vec![0.0_f64; s];
    for pass in passes {
        for (index, value) in pass.gradient.iter().take(s).enumerate() {
            gradient[index] += *value;
        }
    }
    let mut err_gradient = vec![0.0_f64; s];
    let mut gradient_norm_sq = 0.0;
    let mut gradient_inf = 0.0_f64;
    let mut err_gradient_norm_sq = 0.0;
    for index in 0..s {
        let scale: f64 = passes.iter().map(|pass| pass.gradient[index].abs()).sum();
        let block_error: f64 = passes.iter().map(|pass| pass.gradient_error[index]).sum();
        err_gradient[index] = roundoff_gamma(passes.len()) * scale + block_error;
        gradient_norm_sq += gradient[index] * gradient[index];
        gradient_inf = gradient_inf.max(gradient[index].abs());
        err_gradient_norm_sq += err_gradient[index] * err_gradient[index];
    }
    for index in 0..s {
        let mut curvature = 0.0;
        let mut curvature_scale = 0.0;
        let mut terms = 0usize;
        for (position, (pass, layout)) in passes.iter().zip(layouts).enumerate() {
            let n = layout.total;
            for other in 0..s {
                let product = pass.hessian[index * n + other] * step.shared[other];
                curvature += product;
                curvature_scale += product.abs();
                terms += 1;
            }
            for other in 0..layout.local_total() {
                let product = pass.hessian[index * n + s + other] * step.locals[position][other];
                curvature += product;
                curvature_scale += product.abs();
                terms += 1;
            }
        }
        let input_error: f64 = passes
            .iter()
            .map(|pass| roundoff_gamma(pass.hessian_terms) * pass.hessian_abs[index] * delta_inf)
            .sum();
        let err_curvature = roundoff_gamma(terms) * curvature_scale + input_error;
        let value = -gradient[index] - curvature;
        residual.push(value);
        let floor = floors_shared[index] * (1.0 - 8.0 * f64::EPSILON);
        if floor <= 0.0 || !floor.is_finite() {
            return report(
                StationarityCertificate::Unresolved {
                    termination: CertificateTermination::NoPriorFloor,
                },
                None,
                None,
            );
        }
        floor_min = floor_min.min(floor);
        let err_value = err_gradient[index] + err_curvature;
        let value_error = value.abs() + err_value;
        quadratic += step.shared[index] * curvature;
        first += step.shared[index] * value;
        correction += value_error * value_error / floor;
        energy_scale += 0.5 * step.shared[index].abs() * (curvature.abs() + err_curvature)
            + step.shared[index].abs() * value_error;
        first_order_error +=
            0.5 * step.shared[index].abs() * err_curvature + step.shared[index].abs() * err_value;
    }
    for (position, (pass, layout)) in passes.iter().zip(layouts).enumerate() {
        let n = layout.total;
        for index in 0..layout.local_total() {
            let mut curvature = 0.0;
            let mut curvature_scale = 0.0;
            let mut terms = 0usize;
            for other in 0..s {
                let product = pass.hessian[(s + index) * n + other] * step.shared[other];
                curvature += product;
                curvature_scale += product.abs();
                terms += 1;
            }
            for other in 0..layout.local_total() {
                let product =
                    pass.hessian[(s + index) * n + s + other] * step.locals[position][other];
                curvature += product;
                curvature_scale += product.abs();
                terms += 1;
            }
            let err_curvature = roundoff_gamma(terms) * curvature_scale
                + roundoff_gamma(pass.hessian_terms) * pass.hessian_abs[s + index] * delta_inf;
            let mut multiplier_term = 0.0;
            let mut multiplier_scale = 0.0;
            let mut multiplier_terms = 0;
            for entry in layout
                .exposure_weights
                .iter()
                .filter(|entry| entry.slot == s + index)
            {
                let term = step.multipliers[entry.mode] * entry.weight;
                multiplier_term += term;
                multiplier_scale += term.abs();
                multiplier_terms += 1;
            }
            // A constraint-normal shift leaves the tangent model unchanged.
            let raw_gradient = pass.gradient[s + index];
            let shifted_gradient = raw_gradient + multiplier_term;
            let shift_roundoff = roundoff_gamma(2 * multiplier_terms + 1);
            let shift_error =
                shift_roundoff * (raw_gradient.abs() + multiplier_scale) * (1.0 + shift_roundoff);
            let shifted_error = pass.gradient_error[s + index] + shift_error;
            gradient_norm_sq += shifted_gradient * shifted_gradient;
            gradient_inf = gradient_inf.max(shifted_gradient.abs());
            err_gradient_norm_sq += shifted_error * shifted_error;
            let err_value = shifted_error
                + err_curvature
                + roundoff_gamma(1) * (shifted_gradient.abs() + curvature.abs());
            let value = -shifted_gradient - curvature;
            residual.push(value);
            let floor = floors_local[position][index] * (1.0 - 8.0 * f64::EPSILON);
            if floor <= 0.0 || !floor.is_finite() {
                return report(
                    StationarityCertificate::Unresolved {
                        termination: CertificateTermination::NoPriorFloor,
                    },
                    None,
                    None,
                );
            }
            floor_min = floor_min.min(floor);
            let value_error = value.abs() + err_value;
            quadratic += step.locals[position][index] * curvature;
            first += step.locals[position][index] * value;
            correction += value_error * value_error / floor;
            energy_scale +=
                0.5 * step.locals[position][index].abs() * (curvature.abs() + err_curvature)
                    + step.locals[position][index].abs() * value_error;
            first_order_error += 0.5 * step.locals[position][index].abs() * err_curvature
                + step.locals[position][index].abs() * err_value;
        }
    }
    let dim = s + layouts.iter().map(BodyLayout::local_total).sum::<usize>();
    let arithmetic_error = roundoff_gamma(4 * dim.max(1)) * energy_scale;
    let gradient_error_energy = if floor_min.is_finite() && floor_min > 0.0 {
        let scale = 1.0 + roundoff_gamma(4 * dim.max(1));
        let norm = gradient_norm_sq.sqrt() * scale;
        let error = err_gradient_norm_sq.sqrt() * scale;
        (norm * error + 0.5 * error * error) / floor_min * scale
    } else {
        f64::INFINITY
    };
    let lower = (0.5 * quadratic + first).max(0.0);
    let lower_enclosed =
        (lower - gradient_error_energy - arithmetic_error - first_order_error).max(0.0);
    let upper_enclosed =
        lower + 0.5 * correction + gradient_error_energy + arithmetic_error + first_order_error;
    if !(lower_enclosed.is_finite() && upper_enclosed.is_finite()) {
        return report(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
            None,
            None,
        );
    }
    let work = Some(certificate_work(dim, gradient_inf, &residual));
    let bounds = match (Nats::checked(lower_enclosed), Nats::checked(upper_enclosed)) {
        (Some(lower), Some(upper)) => Some(StationarityBounds { lower, upper }),
        _ => None,
    };
    let certificate = if lower_enclosed > fit::STATIONARY_DECREMENT_NATS {
        match Nats::checked(lower_enclosed) {
            Some(lower) => StationarityCertificate::CertifiedNonstationary { lower },
            None => StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
        }
    } else if upper_enclosed <= fit::STATIONARY_DECREMENT_NATS {
        match Nats::checked(upper_enclosed) {
            Some(upper) => StationarityCertificate::CertifiedStationary { upper },
            None => StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
        }
    } else {
        StationarityCertificate::Unresolved {
            termination: CertificateTermination::BoundNotDecisive,
        }
    };
    report(certificate, work, bounds)
}

fn certificate_lower(report: &StationarityReport) -> f64 {
    match report.certificate {
        StationarityCertificate::CertifiedNonstationary { lower } => lower.get(),
        _ => report.bounds.map_or(0.0, |bounds| bounds.lower.get()),
    }
}

fn certificate_upper(report: &StationarityReport) -> Option<f64> {
    report
        .bounds
        .map(|bounds| bounds.upper.get())
        .or(match report.certificate {
            StationarityCertificate::CertifiedStationary { upper } => Some(upper.get()),
            _ => None,
        })
}

fn polish_plateau(
    previous: &mut Option<Nats>,
    plateau: bool,
    report: &StationarityReport,
    iteration: usize,
) -> Option<HierLimitation> {
    let upper = report.bounds.map(|bounds| bounds.upper).filter(|_| plateau);
    let before = std::mem::replace(previous, upper)?;
    let upper = upper?;
    if (before.get() - upper.get()).abs() > CONDITIONAL_PLATEAU_NATS {
        return None;
    }
    Some(if report.certificate.is_certified_stationary() {
        HierLimitation::PolishPlateau { upper, iteration }
    } else {
        HierLimitation::PlateauAboveTolerance { upper, iteration }
    })
}

/// Complete body-block certificate over every body: additive energy bounds.
fn combine_body_certificates(reports: Vec<StationarityReport>) -> StationarityReport {
    let lower: f64 = reports.iter().map(certificate_lower).sum();
    let uppers: Option<Vec<f64>> = reports.iter().map(certificate_upper).collect();
    let upper = uppers.map(|values| values.iter().sum::<f64>());
    let bounds = upper.and_then(|upper| {
        Some(StationarityBounds {
            lower: Nats::checked(lower)?,
            upper: Nats::checked(upper)?,
        })
    });
    let certificate = if lower > fit::STATIONARY_DECREMENT_NATS {
        Nats::checked(lower).map_or(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
            |lower| StationarityCertificate::CertifiedNonstationary { lower },
        )
    } else if upper.is_some_and(|upper| upper <= fit::STATIONARY_DECREMENT_NATS) {
        upper.and_then(Nats::checked).map_or(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
            |upper| StationarityCertificate::CertifiedStationary { upper },
        )
    } else {
        let termination = reports
            .iter()
            .find_map(|report| match report.certificate {
                StationarityCertificate::Unresolved { termination } => Some(termination),
                _ => None,
            })
            .unwrap_or(CertificateTermination::BoundNotDecisive);
        StationarityCertificate::Unresolved { termination }
    };
    let work = reports.iter().filter_map(|report| report.work).fold(
        CertificateWork {
            iterations: 0,
            relative_residual: None,
            dim: 0,
            residual_coordinates: 0,
        },
        |mut total, work| {
            total.iterations += work.iterations;
            total.dim += work.dim;
            total.residual_coordinates += work.residual_coordinates;
            total.relative_residual = match (total.relative_residual, work.relative_residual) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (left, right) => left.or(right),
            };
            total
        },
    );
    StationarityReport {
        origin: CertificateOrigin::PostFitRecertification,
        certificate,
        work: (work.dim > 0).then_some(work),
        bounds,
    }
}

#[allow(clippy::too_many_arguments)]
fn certify_bodies(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    include_recipe: bool,
    remaining: &mut f64,
    response_lambdas: &BTreeMap<FamilyTargetId, StageLambdas>,
) -> StationarityReport {
    let fixed_body = options.body_pin.fixed() || include_recipe;
    let mut reports = Vec::new();
    for (body_index, body) in input.bodies.iter().enumerate() {
        let Some(component) = groups
            .iter()
            .position(|members| members.contains(&body_index))
        else {
            continue;
        };
        let gauge = &gauges[component];
        let mut states = realization_states.to_vec();
        let mut body_state = body_states[body_index].clone();
        let precision = match if fixed_body {
            Ok([[0.0; 6]; 6])
        } else {
            body.transform.covariance().precision()
        } {
            Ok(precision) => precision,
            Err(_) => {
                reports.push(StationarityReport {
                    origin: CertificateOrigin::PostFitRecertification,
                    certificate: StationarityCertificate::Unresolved {
                        termination: CertificateTermination::Nonfinite,
                    },
                    work: None,
                    bounds: None,
                });
                continue;
            }
        };
        let objective = match build_body_objective(
            body,
            &state_indices[body_index],
            &mut states,
            &mut body_state,
            gauge,
            designated[body_index],
            !fixed_body,
            options,
            include_recipe,
            fixed_body,
            response_lambdas,
        ) {
            Ok(objective) => objective,
            Err(_) => {
                reports.push(StationarityReport {
                    origin: CertificateOrigin::PostFitRecertification,
                    certificate: StationarityCertificate::Unresolved {
                        termination: CertificateTermination::InvalidObjective,
                    },
                    work: None,
                    bounds: None,
                });
                continue;
            }
        };
        if objective.blocks.is_empty() {
            continue;
        }
        if !body_exposure_feasible(&objective, &states) {
            reports.push(StationarityReport {
                origin: CertificateOrigin::PostFitRecertification,
                certificate: StationarityCertificate::Unresolved {
                    termination: CertificateTermination::InvalidObjective,
                },
                work: None,
                bounds: None,
            });
            continue;
        }
        if *remaining < objective.sample_cost {
            reports.push(StationarityReport {
                origin: CertificateOrigin::PostFitRecertification,
                certificate: StationarityCertificate::Unresolved {
                    termination: CertificateTermination::WorkLimit,
                },
                work: None,
                bounds: None,
            });
            continue;
        }
        *remaining -= objective.sample_cost;
        let delta_gauge = if fixed_body {
            None
        } else {
            delta_gauge_term(
                &input.bodies,
                &groups[component],
                body_index,
                body_states,
                gauge,
            )
        };
        let layouts: Vec<BodyLayout> = objective
            .blocks
            .iter()
            .map(|block| block.layout.clone())
            .collect();
        let passes = match body_pass_objective(
            &objective,
            body,
            &body_state,
            |index| &states[index],
            looks,
            firmware,
            sigma,
            contributors,
            options,
            &precision,
            fixed_body,
            delta_gauge.as_ref(),
        ) {
            Ok(passes) => passes,
            Err(_) => {
                reports.push(StationarityReport {
                    origin: CertificateOrigin::PostFitRecertification,
                    certificate: StationarityCertificate::Unresolved {
                        termination: CertificateTermination::InvalidObjective,
                    },
                    work: None,
                    bounds: None,
                });
                continue;
            }
        };
        if passes.iter().any(|pass| pass.infeasible) {
            reports.push(StationarityReport {
                origin: CertificateOrigin::PostFitRecertification,
                certificate: StationarityCertificate::Unresolved {
                    termination: CertificateTermination::InvalidObjective,
                },
                work: None,
                bounds: None,
            });
            continue;
        }
        let (floors_shared, floors_local) =
            body_floors(&objective, &precision, options, delta_gauge.as_ref());
        reports.push(certify_body_pass(
            &passes,
            &layouts,
            &floors_shared,
            &floors_local,
        ));
    }
    if reports.is_empty() {
        return StationarityReport {
            origin: CertificateOrigin::PostFitRecertification,
            certificate: StationarityCertificate::Unresolved {
                termination: CertificateTermination::InvalidObjective,
            },
            work: None,
            bounds: None,
        };
    }
    combine_body_certificates(reports)
}

#[allow(clippy::too_many_arguments)]
fn diag_body_cost(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    looks: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
) -> f64 {
    let mut cost = 0.0;
    for (body_index, body) in input.bodies.iter().enumerate() {
        let Some(component) = groups
            .iter()
            .position(|members| members.contains(&body_index))
        else {
            continue;
        };
        let mut states = realization_states.to_vec();
        let mut body_state = body_states[body_index].clone();
        let Ok(precision) = body.transform.covariance().precision() else {
            continue;
        };
        let Ok(objective) = build_body_objective(
            body,
            &state_indices[body_index],
            &mut states,
            &mut body_state,
            &gauges[component],
            designated[body_index],
            groups[component].len() > 1,
            options,
            false,
            options.body_pin.fixed(),
            &BTreeMap::new(),
        ) else {
            continue;
        };
        let Ok(passes) = body_pass_objective(
            &objective,
            body,
            &body_state,
            |index| &states[index],
            looks,
            firmware,
            sigma,
            contributors,
            options,
            &precision,
            options.body_pin.fixed(),
            None,
        ) else {
            continue;
        };
        cost += passes.iter().map(|pass| pass.cost).sum::<f64>();
    }
    cost
}

/// One shifted state: body cost at the re-solved Look, the Look objective, its sample term,
/// the body cost at the baseline Look, the solved Look and its theta.
#[allow(clippy::too_many_arguments)]
struct ShiftState {
    body_cost: f64,
    look_cost: f64,
    sample: f64,
    fixed_look_body: f64,
    /// Look objective and sample term at the shifted pool with the baseline Look.
    fixed_look_cost: f64,
    fixed_look_sample: f64,
    look: Look,
    theta: Vec<f64>,
    lambdas: StageLambdas,
    final_state: Option<FinalStageState>,
}

#[allow(clippy::too_many_arguments)]
fn diag_shift_state(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    look_map: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    family: &FamilyData,
    warm: &Look,
    theta: Option<&[f64]>,
    lambdas: StageLambdas,
    final_state: Option<FinalStageState>,
    shift: f64,
) -> Option<ShiftState> {
    let family_id = &family.target.family;
    let designated_body = family_designated(&input.bodies, groups, gauges, family_id);
    let mut shifted = realization_states.to_vec();
    for (body_index, body) in input.bodies.iter().enumerate() {
        for (realization_index, realization) in body.realizations.iter().enumerate() {
            let state_index = state_indices[body_index][realization_index];
            for (image_index, tag) in realization.images.iter().enumerate() {
                if tag.image.intent == ImageIntent::Native {
                    shifted[state_index].nuisances[image_index][0] += shift;
                }
            }
        }
    }
    let pool = family_pool(
        family_id,
        None,
        &input.bodies,
        state_indices,
        body_states,
        &shifted,
        false,
        false,
        designated_body.as_deref(),
        firmware,
        &options.fit,
    );
    if pool.images.is_empty() {
        return None;
    }
    let clip_k = pool.nominal_clip.unwrap_or(0.03);
    let scales = sigma_pairs(contributors, sigma);
    let nuisances = pool_nuisances(&pool, &shifted);
    let mut budget = f64::INFINITY;
    let solved = fit::run_look_only_rows(
        &pool.images,
        &options.fit,
        Some(warm),
        clip_k,
        &pool.rows,
        family.previous_support.as_ref(),
        theta,
        Some(&nuisances),
        Some(lambdas),
        final_state,
        false,
        &scales,
        &mut budget,
        fit::ProbeRequest::Compute,
    )
    .ok()?;
    let mut shifted_looks = look_map.clone();
    shifted_looks.insert(family_id.clone(), solved.look.clone());
    let body_cost = diag_body_cost(
        input,
        state_indices,
        body_states,
        &shifted,
        &shifted_looks,
        firmware,
        groups,
        gauges,
        designated,
        sigma,
        contributors,
        options,
    );
    let fixed_look_body = diag_body_cost(
        input,
        state_indices,
        body_states,
        &shifted,
        look_map,
        firmware,
        groups,
        gauges,
        designated,
        sigma,
        contributors,
        options,
    );
    let (look_cost, sample) = fit::diag_look_cost(
        &pool.images,
        &options.fit,
        Some(&solved.look),
        clip_k,
        &pool.rows,
        Some(&solved.theta),
        Some(&nuisances),
        solved.lambdas,
        &scales,
    )
    .ok()?;
    let (fixed_look_cost, fixed_look_sample) = fit::diag_look_cost(
        &pool.images,
        &options.fit,
        Some(warm),
        clip_k,
        &pool.rows,
        theta,
        Some(&nuisances),
        lambdas,
        &scales,
    )
    .ok()?;
    Some(ShiftState {
        body_cost,
        look_cost,
        sample,
        fixed_look_body,
        fixed_look_cost,
        fixed_look_sample,
        look: solved.look,
        theta: solved.theta,
        lambdas: solved.lambdas,
        final_state: solved.final_state,
    })
}

/// Shift every native image's exposure nuisance, re-solve the Look with the body held,
/// and report the total objective at each state.
#[allow(clippy::too_many_arguments)]
fn diag_exposure_shift(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    look_map: &BTreeMap<LookId, Look>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    family_theta: &BTreeMap<LookId, Vec<f64>>,
    family_lambdas: &BTreeMap<LookId, StageLambdas>,
    family_final_state: &BTreeMap<LookId, FinalStageState>,
) {
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(warm) = look_map.get(family_id) else {
            continue;
        };
        let theta = family_theta.get(family_id).map(Vec::as_slice);
        let lambdas = family_lambdas
            .get(family_id)
            .copied()
            .unwrap_or(options.fit.initial_lambdas);
        let final_state = family_final_state.get(family_id).copied();
        let report = |label: &str, shift: f64, state: &ShiftState| {
            eprintln!(
                "hier shift {label} {shift:+.3} family {family_id} total {:.12e} body {:.12e} look {:.12e} sample {:.12e} fixed_look_total {:.12e} fixed_look_body {:.12e} fixed_look_look {:.12e} fixed_look_sample {:.12e}",
                state.body_cost + state.look_cost - state.sample,
                state.body_cost,
                state.look_cost,
                state.sample,
                state.fixed_look_body + state.fixed_look_cost - state.fixed_look_sample,
                state.fixed_look_body,
                state.fixed_look_cost,
                state.fixed_look_sample
            );
        };
        let Some(base) = diag_shift_state(
            input,
            state_indices,
            body_states,
            realization_states,
            look_map,
            firmware,
            groups,
            gauges,
            designated,
            sigma,
            contributors,
            options,
            family,
            warm,
            theta,
            lambdas,
            final_state,
            0.0,
        ) else {
            continue;
        };
        report("baseline", 0.0, &base);
        let baseline_total = base.body_cost + base.look_cost - base.sample;
        let baseline_fixed_total =
            base.fixed_look_body + base.fixed_look_cost - base.fixed_look_sample;
        let mut last: Option<(f64, ShiftState)> = None;
        for shift in [0.02_f64, 0.05, 0.1, -0.02, -0.05, -0.1] {
            let Some(state) = diag_shift_state(
                input,
                state_indices,
                body_states,
                realization_states,
                look_map,
                firmware,
                groups,
                gauges,
                designated,
                sigma,
                contributors,
                options,
                family,
                warm,
                theta,
                lambdas,
                final_state,
                shift,
            ) else {
                continue;
            };
            report("warm-from-baseline", shift, &state);
            eprintln!(
                "hier shift slope {shift:+.3} envelope_slope {:.6e} fixed_look_slope {:.6e}",
                (state.body_cost + state.look_cost - state.sample - baseline_total) / shift,
                (state.fixed_look_body + state.fixed_look_cost
                    - state.fixed_look_sample
                    - baseline_fixed_total)
                    / shift
            );
            if shift < -0.09 {
                last = Some((shift, state));
            }
        }
        if let Some((_, state)) = last {
            let Some(returned) = diag_shift_state(
                input,
                state_indices,
                body_states,
                realization_states,
                look_map,
                firmware,
                groups,
                gauges,
                designated,
                sigma,
                contributors,
                options,
                family,
                &state.look,
                Some(&state.theta),
                state.lambdas,
                state.final_state,
                0.0,
            ) else {
                continue;
            };
            report("return-to-zero", 0.0, &returned);
            eprintln!(
                "hier shift return-to-zero delta_from_baseline {:.12e}",
                returned.body_cost + returned.look_cost - returned.sample - baseline_total
            );
        }
    }
}

#[cfg(test)]
fn apply_delta_gauge(states: &mut [BodyState], active: &[Vec<usize>]) {
    let total: f64 = active.iter().map(|indices| indices.len() as f64).sum();
    if total <= 0.0 {
        return;
    }
    let mut mean = [0.0_f64; 6];
    for (state, indices) in states.iter().zip(active.iter()) {
        let weight = indices.len() as f64;
        for (slot, value) in mean.iter_mut().zip(state.delta.params().iter()) {
            *slot += weight * value / total;
        }
    }
    for state in states.iter_mut() {
        let mut params = state.delta.params();
        for (value, shift) in params.iter_mut().zip(mean.iter()) {
            *value -= shift;
        }
        if let Ok(delta) = Delta6::new(params) {
            state.delta = delta;
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn apply_component_gauge(
    body_states: &mut [BodyState],
    members: &[usize],
    bodies: &[BodyData],
    include_recipe: bool,
) {
    let active: Vec<Vec<usize>> = members
        .iter()
        .map(|body_index| {
            let count = bodies[*body_index]
                .realizations
                .iter()
                .flat_map(|realization| realization.images.iter())
                .filter(|tag| include_recipe || tag.image.intent == ImageIntent::Native)
                .count();
            (0..count).collect()
        })
        .collect();
    let mut local: Vec<BodyState> = members
        .iter()
        .map(|index| body_states[*index].clone())
        .collect();
    apply_delta_gauge(&mut local, &active);
    for (position, index) in members.iter().enumerate() {
        body_states[*index] = local[position].clone();
    }
}

/// Everything a trial rebuilds before it can evaluate the rows a later block sees.
struct TrialContext<'a> {
    input: &'a HierInput,
    state_indices: &'a [Vec<usize>],
    realization_states: &'a [RealizationState],
    groups: &'a [Vec<usize>],
    gauges: &'a [ComponentGauge],
    firmware: &'a BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    look_map: &'a BTreeMap<LookId, Look>,
    contributors: &'a [ContributorId],
    sigma: &'a [f64],
    stage: FitStage,
    options: &'a HierOptions,
}

/// Sample work and pass count charged by a trial.
struct TrialWork<'a> {
    remaining: &'a mut f64,
    evaluations: &'a mut usize,
}

impl TrialContext<'_> {
    /// Whether the current stage's rows stay inside the evaluator domain.
    fn states_feasible(
        &self,
        candidate: &[BodyState],
        members: &[usize],
        work: &mut TrialWork<'_>,
    ) -> Result<bool> {
        for family in &self.input.families {
            let family_id = &family.target.family;
            let Some(look) = self.look_map.get(family_id) else {
                continue;
            };
            if !members.iter().any(|index| {
                self.input.bodies[*index]
                    .realizations
                    .iter()
                    .any(|realization| {
                        &realization.target.family == family_id
                            && (self.stage == FitStage::Published
                                || realization
                                    .images
                                    .iter()
                                    .any(|tag| tag.image.intent == ImageIntent::Native))
                    })
            }) {
                continue;
            }
            let designated_body =
                family_designated(&self.input.bodies, self.groups, self.gauges, family_id);
            let pool = family_pool(
                family_id,
                None,
                &self.input.bodies,
                self.state_indices,
                candidate,
                self.realization_states,
                self.stage == FitStage::Published,
                true,
                designated_body.as_deref(),
                self.firmware,
                &self.options.fit,
            );
            if pool.images.is_empty() {
                continue;
            }
            let row_exclusions: Vec<&[usize]> = if matches!(family.mode, FamilyMode::Pinned(_)) {
                pool.origins
                    .iter()
                    .map(|&(state, image, _)| {
                        self.realization_states[state]
                            .pinned_look_exclusions
                            .get(image)
                            .and_then(Option::as_ref)
                            .map_or(&[][..], |eligibility| eligibility.rows.as_slice())
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let feasible = fit::look_rows_feasible(
                &pool.images,
                &pool.rows,
                pool.nominal_clip.unwrap_or(0.03),
                look,
                &self.options.fit,
                &sigma_pairs(self.contributors, self.sigma),
                &row_exclusions,
                work.remaining,
                work.evaluations,
            )?;
            if !feasible {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Apply every component's designated pin, all or nothing.
    fn apply_pins(&self, body_states: &mut [BodyState], work: &mut TrialWork<'_>) -> Result<bool> {
        let mut candidate = body_states.to_vec();
        let mut changed = false;
        for (component, members) in self.groups.iter().enumerate() {
            let gauge = &self.gauges[component];
            for index in members {
                let designated = self.input.bodies[*index].id.as_str() == gauge.designated.as_str();
                changed |= enforce_body_gauge(
                    &mut candidate[*index],
                    &self.input.bodies[*index].id,
                    gauge,
                    designated,
                    self.options,
                );
            }
        }
        if !changed {
            return Ok(true);
        }
        for members in self.groups {
            if !self.states_feasible(&candidate, members, work)? {
                return Ok(false);
            }
        }
        body_states.clone_from_slice(&candidate);
        Ok(true)
    }

    /// Apply one component's delta recentre, all or nothing.
    #[cfg(test)]
    fn apply_recentre(
        &self,
        body_states: &mut [BodyState],
        component: usize,
        include_recipe: bool,
        work: &mut TrialWork<'_>,
    ) -> Result<bool> {
        let members = &self.groups[component];
        let mut candidate = body_states.to_vec();
        apply_component_gauge(&mut candidate, members, &self.input.bodies, include_recipe);
        if !self.states_feasible(&candidate, members, work)? {
            return Ok(false);
        }
        body_states.clone_from_slice(&candidate);
        Ok(true)
    }
}

fn profiled_ids<'a>(
    contributors: &'a [ContributorId],
    rows: &'a [Vec<SigmaSample>],
) -> impl Iterator<Item = ContributorId> + 'a {
    contributors
        .iter()
        .zip(rows)
        .filter_map(|(id, rows)| (!rows.is_empty()).then_some(*id))
}

fn merge_noise_rows(destination: &mut [Vec<SigmaSample>], source: Vec<Vec<SigmaSample>>) {
    for (destination, source) in destination.iter_mut().zip(source) {
        if destination.is_empty() {
            *destination = source;
        } else {
            destination.extend(source);
        }
    }
}

fn update_sigma(sigma: &mut [f64], pairs: &[Vec<SigmaSample>], options: &FitOptions) {
    let (a, b) = options.sigma_prior;
    let nu = options.nu;
    for (index, list) in pairs.iter().enumerate() {
        if list.is_empty() {
            continue;
        }
        let mut low = -6.0_f64;
        let mut high = 6.0_f64;
        for _ in 0..48 {
            let mid = 0.5 * (low + high);
            let mut derivative = 2.0 * a - 2.0 * b * libm::exp(-2.0 * mid);
            for sample in list {
                derivative += sample.d_log_sigma(mid, nu);
            }
            if derivative > 0.0 {
                high = mid;
            } else {
                low = mid;
            }
        }
        sigma[index] = 0.5 * (low + high);
    }
}

fn require_feasible_projection(evaluated: &crate::predict::EvalOutput, what: &str) -> Result<()> {
    if evaluated.penalty.is_some() {
        return Ok(());
    }
    Err(FitError::Hierarchy(match evaluated.violation {
        Some(violation) => format!("{what} sample left the inverse domain: {violation}"),
        None => format!("{what} sample left the inverse domain"),
    }))
}

/// Per-image projections of the residual onto the firmware-offset basis, for
/// [`crate::detect_split`]; a retained sample outside the inverse domain is an error.
pub fn firmware_images(
    look: &Look,
    images: &[FitImage],
    nuisances: &[ImageNuisances],
    firmware: &[FirmwareId],
    space: looklab_color::RgbSpace,
    clips: &[f64],
    options: &FitOptions,
) -> Result<Vec<crate::epoch::ImageProjection>> {
    if images.len() != nuisances.len()
        || images.len() != firmware.len()
        || images.len() != clips.len()
    {
        return Err(FitError::Hierarchy(
            "images, nuisances, firmware tags and clips must have equal length".to_string(),
        ));
    }
    let Ok(problem) = Problem::new_with(images, None, options) else {
        return Err(FitError::Hierarchy(
            "firmware projection pool is empty".to_string(),
        ));
    };
    let layout = problem.layout.clone();
    let mut per_image: Vec<Vec<crate::epoch::SampleProjection>> = vec![Vec::new(); images.len()];
    let mut jac = Jac::default();
    for sample in &problem.samples {
        if sample.observation.censored() {
            continue;
        }
        let index = sample.image as usize;
        let nuisance = nuisances[index];
        let context = ImageCtx {
            transform: images[index].transform,
            a0: images[index].transform,
            space,
            exposure_scale: libm::pow(2.0, nuisance.exposure),
            wb_r: libm::exp(nuisance.wb_log_r),
            wb_b: libm::exp(nuisance.wb_log_b),
            tone_clamp: [crate::predict::ToneClamp::Interior; TONE_COEFS],
        };
        let evaluated = evaluate_sample(
            look,
            &layout,
            &context,
            &ColumnMap::default(),
            sample.rgb,
            clips[index],
            &[],
            &sample.target,
            &mut jac,
        );
        require_feasible_projection(&evaluated, "firmware projection")?;
        let residual = evaluated.residual;
        let mut basis = [[0.0_f64; 3]; crate::epoch::PROJECTION_DIM];
        for (column, derivative) in jac.cols.iter().zip(jac.derivs.iter()) {
            let column = *column as usize;
            if column == layout.tone_c0 {
                for channel in 0..3 {
                    basis[0][channel] += derivative[channel];
                }
            } else if layout.g.contains(&column) {
                for channel in 0..3 {
                    basis[1][channel] += derivative[channel];
                }
            }
        }
        per_image[index].push(crate::epoch::SampleProjection {
            residual,
            basis,
            weight: sample.weight,
        });
    }
    let groups = firmware_groups(firmware);
    Ok(per_image
        .into_iter()
        .enumerate()
        .map(|(index, samples)| crate::epoch::ImageProjection {
            group: groups[&firmware[index]],
            samples,
        })
        .collect())
}

fn firmware_groups(firmware: &[FirmwareId]) -> BTreeMap<FirmwareId, u32> {
    let mut ids: Vec<FirmwareId> = firmware.to_vec();
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .enumerate()
        .map(|(index, id)| (id, index as u32))
        .collect()
}

/// Firmware basis at every v1 probe, for the predicted-difference effect gate.
pub fn firmware_probe_basis(look: &Look) -> Vec<[[f64; 3]; FIRMWARE_PARAMETERS]> {
    let layout = Layout::with_response(1, 0, 1, 0);
    let probes = looklab_model::probes::v1();
    let mut jac = Jac::default();
    let mut out = Vec::with_capacity(probes.probes.len());
    for probe in &probes.probes {
        let _ = crate::predict::evaluate_probe(look, &layout, probe.xyz, &mut jac);
        let mut basis = [[0.0_f64; 3]; FIRMWARE_PARAMETERS];
        for (column, derivative) in jac.cols.iter().zip(jac.derivs.iter()) {
            let column = *column as usize;
            if column == layout.tone_c0 {
                for channel in 0..3 {
                    basis[0][channel] += derivative[channel];
                }
            } else if layout.g.contains(&column) {
                for channel in 0..3 {
                    basis[1][channel] += derivative[channel];
                }
            }
        }
        out.push(basis);
    }
    out
}

fn pool_nuisances(pool: &FamilyPool<'_>, realization_states: &[RealizationState]) -> Vec<[f64; 3]> {
    pool.origins
        .iter()
        .map(|(state_index, image_index, xi)| {
            let nuisance = realization_states[*state_index].nuisances[*image_index];
            [xi + nuisance[0], nuisance[1], nuisance[2]]
        })
        .collect()
}

fn apply_family_theta(
    theta: &[f64],
    layout: &Layout,
    origins: &[(usize, usize, f64)],
    realization_states: &mut [RealizationState],
) {
    for (index, (state_index, image_index, xi)) in origins.iter().enumerate() {
        let range = layout.image(index);
        realization_states[*state_index].nuisances[*image_index] = [
            theta[range.start] - xi,
            theta[range.start + 1],
            theta[range.start + 2],
        ];
    }
}

struct FamilyPool<'a> {
    images: Vec<FitImage>,
    rows: Vec<RowModel<'a>>,
    clips: Vec<f64>,
    groups: Vec<BodyGroup>,
    firmware: Vec<FamilyFirmwareId>,
    nominal_clip: Option<f64>,
    /// `(realization state index, image index within the realization, body mode offset)` per pool image.
    origins: Vec<(usize, usize, f64)>,
}

struct ReservedPool<'a> {
    images: Vec<FitImage>,
    rows: Vec<RowModel<'a>>,
    groups: Vec<ReservedGroup>,
}

struct ReservedGroup {
    body: BodyId,
    images: Vec<usize>,
    reserved_units: usize,
}

#[allow(clippy::too_many_arguments)]
fn family_pool<'a>(
    family: &LookId,
    exact_target: Option<&FamilyTargetId>,
    bodies: &[BodyData],
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &'a [RealizationState],
    include_recipe: bool,
    bake_nuisances: bool,
    designated: Option<&str>,
    firmware_offsets: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    options: &FitOptions,
) -> FamilyPool<'a> {
    let mut images = Vec::new();
    let mut rows = Vec::new();
    let mut clips = Vec::new();
    let mut groups = Vec::new();
    let mut firmware = Vec::new();
    let mut origins = Vec::new();
    let mut nominal_clip = None;
    let mut group = 0usize;
    for (body_index, body) in bodies.iter().enumerate() {
        let body_state = &body_states[body_index];
        let mut indices = Vec::new();
        for (realization_index, realization) in body.realizations.iter().enumerate() {
            if &realization.target.family != family {
                continue;
            }
            if let Some(exact) = exact_target
                && &realization.target != exact
            {
                continue;
            }
            let state_index = state_indices[body_index][realization_index];
            let state = &realization_states[state_index];
            let mut included = false;
            for (index, tag) in realization.images.iter().enumerate() {
                if (!include_recipe && tag.image.intent != ImageIntent::Native)
                    || state
                        .pinned_look_exclusions
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some_and(|eligibility| eligibility.record.unusable.is_some())
                    || !crate::problem::has_likelihood_mass(
                        &tag.image,
                        tag.image.stage_weights.look(),
                        options,
                    )
                {
                    continue;
                }
                let omega = body_state.omega(tag.wb_mode);
                let nuisance = state.nuisances[index];
                let (wb_r, wb_b, exposure) = if bake_nuisances {
                    (
                        omega[0] + nuisance[1],
                        omega[1] + nuisance[2],
                        body_state.xi(tag.image.exposure_mode) + nuisance[0].clamp(-8.0, 8.0),
                    )
                } else {
                    (
                        omega[0],
                        omega[1],
                        body_state.xi(tag.image.exposure_mode)
                            + tag.image.exposure_hint.clamp(-8.0, 8.0),
                    )
                };
                let gain = Mat3::diag([libm::exp(wb_r), 1.0, libm::exp(wb_b)]);
                let mut image = tag.image.with_weights(tag.image.stage_weights.look());
                image.transform = tag
                    .image
                    .transform
                    .mul(&body_state.delta.transform())
                    .mul(&gain);
                image.exposure_hint = exposure;
                image.exposure_mode = ExposureModeId(0);
                indices.push(images.len());
                images.push(image);
                origins.push((state_index, index, body_state.xi(tag.image.exposure_mode)));
                let firmware_key = realization.firmware_key(&tag.firmware);
                rows.push(RowModel {
                    group,
                    model: state.response.as_ref(),
                    clip_k: state.clip,
                    firmware: firmware_offsets
                        .get(&firmware_key)
                        .copied()
                        .unwrap_or([0.0; 2]),
                    eligible_transform: tag.image.transform,
                    eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                });
                clips.push(state.clip);
                firmware.push(firmware_key);
                included = true;
            }
            if included {
                let is_designated = designated.is_some_and(|id| body.id.as_str() == id);
                if nominal_clip.is_none() || is_designated {
                    nominal_clip = Some(state.clip);
                }
                group += 1;
            }
        }
        if !indices.is_empty() {
            groups.push(BodyGroup {
                body: body.id.clone(),
                images: indices,
            });
        }
    }
    FamilyPool {
        images,
        rows,
        clips,
        groups,
        firmware,
        nominal_clip,
        origins,
    }
}

/// Whether the initial evaluation uses supplied solver state.
fn has_warm_start(input: &HierInput, options: &HierOptions) -> bool {
    options.resume.is_some()
        || input.bodies.iter().any(|body| {
            body.warm.is_some()
                || body
                    .realizations
                    .iter()
                    .any(|realization| realization.warm.is_some())
        })
}

/// Read-only state of one per-family stage. A family's solve reads and its result writes only
/// that family's realizations and firmware keys, so the solves of one stage are independent.
struct FamilyStage<'a> {
    input: &'a HierInput,
    state_indices: &'a [Vec<usize>],
    groups: &'a [Vec<usize>],
    gauges: &'a [ComponentGauge],
    body_states: &'a [BodyState],
    realization_states: &'a [RealizationState],
    firmware: &'a BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    contributors: &'a [ContributorId],
    sigma: &'a [f64],
    options: &'a HierOptions,
}

/// A conditional Look solve, before it is written back.
struct FamilySolve {
    result: fit::LookOnlyResult,
    layout: Layout,
    origins: Vec<(usize, usize, f64)>,
    deferred: Option<fit::DeferredProbes>,
}

/// Feasible firmware offsets of one family, before they are written back.
#[derive(Default)]
struct FirmwareEstimate {
    accepted: Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    evaluations: usize,
}

struct ProbeBinding {
    probes: ProbeUncertainty,
    density: Density,
    output_space: RgbSpace,
    held_out: Result<HeldOutEvidence>,
    holdout_measurements: HoldoutMeasurements,
}

impl<'a> FamilyStage<'a> {
    fn pool(&self, family: &LookId, bake_nuisances: bool) -> FamilyPool<'a> {
        let designated = family_designated(&self.input.bodies, self.groups, self.gauges, family);
        family_pool(
            family,
            None,
            &self.input.bodies,
            self.state_indices,
            self.body_states,
            self.realization_states,
            false,
            bake_nuisances,
            designated.as_deref(),
            self.firmware,
            &self.options.fit,
        )
    }

    fn reserved_pool<'b>(
        &'b self,
        family: &LookId,
        transfer: Option<(&BodyId, &'b RealizationFit)>,
    ) -> ReservedPool<'b> {
        let mut pool = ReservedPool {
            images: Vec::new(),
            rows: Vec::new(),
            groups: Vec::new(),
        };
        let mut group = 0;
        for (body_index, body) in self.input.bodies.iter().enumerate() {
            if transfer.is_some_and(|(id, _)| id != &body.id) {
                continue;
            }
            let conditional_body = transfer.and_then(|(_, fit)| {
                fit.state
                    .bodies
                    .iter()
                    .find(|state| state.id == body.id)
                    .map(|state| BodyState::from_warm(&state.state))
            });
            let body_state = conditional_body
                .as_ref()
                .unwrap_or(&self.body_states[body_index]);
            let mut indices = Vec::new();
            let mut units = BTreeSet::new();
            let mut member = false;
            for (realization_index, realization) in body.realizations.iter().enumerate() {
                if &realization.target.family != family {
                    continue;
                }
                member = true;
                let Some(reserved) = self
                    .options
                    .reserved_holdouts
                    .iter()
                    .find(|reserved| reserved.realization == realization.id)
                else {
                    continue;
                };
                units.extend(reserved.units.iter().copied());
                let state =
                    &self.realization_states[self.state_indices[body_index][realization_index]];
                let (model, clip) = if let Some((_, fit)) = transfer {
                    let Some(parameters) = fit
                        .realizations
                        .iter()
                        .find(|parameters| parameters.id == realization.id)
                    else {
                        continue;
                    };
                    (parameters.model.as_ref(), parameters.clip_k)
                } else {
                    (state.response.as_ref(), state.clip)
                };
                for tag in &reserved.images {
                    if tag.image.intent != ImageIntent::Native
                        || !crate::problem::has_likelihood_mass(
                            &tag.image,
                            tag.image.stage_weights.look(),
                            &self.options.fit,
                        )
                    {
                        continue;
                    }
                    let Some((_, omega)) = body_state
                        .omega
                        .iter()
                        .find(|(class, _)| *class == tag.wb_mode)
                    else {
                        continue;
                    };
                    let Some((_, exposure)) = body_state
                        .xi
                        .iter()
                        .find(|(mode, _)| *mode == tag.image.exposure_mode)
                    else {
                        continue;
                    };
                    let gain = Mat3::diag([libm::exp(omega[0]), 1.0, libm::exp(omega[1])]);
                    let mut image = tag.image.with_weights(tag.image.stage_weights.look());
                    image.transform = image
                        .transform
                        .mul(&body_state.delta.transform())
                        .mul(&gain);
                    image.exposure_hint = exposure + tag.image.exposure_hint.clamp(-8.0, 8.0);
                    image.exposure_mode = ExposureModeId(0);
                    indices.push(pool.images.len());
                    pool.images.push(image);
                    let firmware = if transfer.is_some() {
                        [0.0; 2]
                    } else {
                        self.firmware
                            .get(&realization.firmware_key(&tag.firmware))
                            .copied()
                            .unwrap_or([0.0; 2])
                    };
                    pool.rows.push(RowModel {
                        group,
                        model,
                        clip_k: clip,
                        firmware,
                        eligible_transform: tag.image.transform,
                        eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                    });
                }
                group += 1;
            }
            if member {
                pool.groups.push(ReservedGroup {
                    body: body.id.clone(),
                    images: indices,
                    reserved_units: units.len(),
                });
            }
        }
        pool
    }

    fn measure_holdouts(
        &self,
        family: &FamilyData,
        training: &FamilyPool<'_>,
        look: &Look,
        clip_k: f64,
        pin: &crate::model_error::ConditionalHoldout<'_>,
    ) -> (
        Result<crate::model_error::HoldoutDiscrepancy>,
        Option<crate::model_error::HoldoutDiscrepancy>,
        Option<FitError>,
    ) {
        use crate::model_error::{DiscrepancyAccumulator, UnsupportedHoldout};
        let reserved = self.reserved_pool(&family.target.family, None);
        let mut cohort = DiscrepancyAccumulator::cohort();
        let mut transfer = DiscrepancyAccumulator::transfer();
        let mut cohort_error = None;
        for group in &reserved.groups {
            if let Err(error) = cohort.score(
                &group.body,
                &reserved.images,
                &reserved.rows,
                &group.images,
                group.reserved_units,
                look,
                &self.options.fit,
                clip_k,
                pin.sigma,
            ) {
                cohort.unavailable(
                    &group.body,
                    &reserved.images,
                    &group.images,
                    group.reserved_units,
                    UnsupportedHoldout::ConditionalRefitFailed,
                );
                if !matches!(error, FitError::HeldOutRefitNotConverged) || cohort_error.is_none() {
                    cohort_error = Some(error);
                }
            }
            if group.images.is_empty() {
                transfer.unavailable(
                    &group.body,
                    &reserved.images,
                    &group.images,
                    group.reserved_units,
                    if group.reserved_units == 0 {
                        UnsupportedHoldout::NoReservedUnit
                    } else {
                        UnsupportedHoldout::NoUsableCapture
                    },
                );
                continue;
            }
            let kept: Vec<_> = training
                .groups
                .iter()
                .filter(|candidate| candidate.body != group.body)
                .flat_map(|candidate| candidate.images.iter().copied())
                .collect();
            if kept.is_empty() {
                transfer.unavailable(
                    &group.body,
                    &reserved.images,
                    &group.images,
                    group.reserved_units,
                    UnsupportedHoldout::NoOtherBody,
                );
                continue;
            }
            let result = self
                .transfer_fold(family, training, &group.body, &kept, clip_k, pin)
                .and_then(|(fold_look, fit)| {
                    let held = self.reserved_pool(&family.target.family, Some((&group.body, &fit)));
                    let held_group = held
                        .groups
                        .iter()
                        .find(|candidate| candidate.body == group.body)
                        .ok_or_else(|| FitError::Hierarchy("missing transfer body".into()))?;
                    transfer.score(
                        &group.body,
                        &held.images,
                        &held.rows,
                        &held_group.images,
                        held_group.reserved_units,
                        &fold_look,
                        &self.options.fit,
                        clip_k,
                        pin.sigma,
                    )
                });
            if let Err(error) = result {
                tracing::info!(body = %group.body, %error, "transfer fold failed");
                transfer.unavailable(
                    &group.body,
                    &reserved.images,
                    &group.images,
                    group.reserved_units,
                    UnsupportedHoldout::ConditionalRefitFailed,
                );
            }
        }
        (cohort.finish(), transfer.finish().ok(), cohort_error)
    }

    fn transfer_fold(
        &self,
        family: &FamilyData,
        training: &FamilyPool<'_>,
        body: &BodyId,
        kept: &[usize],
        clip_k: f64,
        pin: &crate::model_error::ConditionalHoldout<'_>,
    ) -> Result<(Look, RealizationFit)> {
        let look = crate::model_error::fit_transfer_look(
            &training.images,
            &training.rows,
            kept,
            &self.options.fit,
            clip_k,
            pin,
        )?;
        let body_index = self
            .input
            .bodies
            .iter()
            .position(|candidate| &candidate.id == body)
            .ok_or_else(|| FitError::Hierarchy("missing transfer body".into()))?;
        let mut held = self.input.bodies[body_index].clone();
        held.realizations
            .retain(|realization| realization.target == family.target);
        for realization in &mut held.realizations {
            realization.warm = None;
        }
        let body_pin = self.body_states[body_index].to_warm();
        held.warm = Some(body_pin.clone());
        let input = HierInput {
            families: vec![FamilyData::pinned(family.target.clone(), look.clone())],
            bodies: vec![held],
        };
        let mut options = self.options.clone();
        options.body_pin = BodyPin::Published(vec![BodyResume {
            id: body.clone(),
            state: body_pin,
        }]);
        options.resume = None;
        options.firmware.clear();
        options.reserved_holdouts.clear();
        options.pinned_native_exposures.clear();
        options.pinned_sigma = pin.sigma.iter().copied().collect();
        options
            .pinned_lambdas
            .insert(family.target.clone(), pin.lambdas);
        options
            .gauges
            .retain(|gauge| gauge.designated.as_str() == body.as_str());
        options.gauge_scopes.clear();
        options.fit.recipe_sweeps = 0;
        let fit = fit_realizations_impl(&input, &options)?;
        if !fit.diagnostics.converged {
            return Err(FitError::HeldOutRefitNotConverged);
        }
        Ok((look, fit))
    }

    /// `None` when the family has no native images.
    fn solve_look(
        &self,
        family: &FamilyData,
        initial: Option<&Look>,
        theta: Option<&[f64]>,
        lambdas: Option<StageLambdas>,
        radius: Option<FinalStageState>,
        remaining: &mut f64,
    ) -> Result<Option<FamilySolve>> {
        let pool = self.pool(&family.target.family, false);
        if pool.images.is_empty() {
            return Ok(None);
        }
        let nuisances = pool_nuisances(&pool, self.realization_states);
        let scales = sigma_pairs(self.contributors, self.sigma);
        let problem = Problem::new_with_rows(&pool.images, &pool.rows, &self.options.fit)?;
        let layout = problem.layout.clone();
        drop(problem);
        let mut deferred = None;
        let result = fit::run_look_only_rows_with_capture_coordinates(
            &pool.images,
            &self.options.fit,
            initial,
            pool.nominal_clip.unwrap_or(0.03),
            &pool.rows,
            family.previous_support.as_ref(),
            theta,
            Some(&nuisances),
            lambdas,
            radius,
            theta.is_none(),
            Some(fit::CaptureCoordinates {
                exposure_offsets: pool.origins.iter().map(|origin| origin.2).collect(),
                pins: self.options.pinned_captures.clone(),
            }),
            &scales,
            remaining,
            fit::ProbeRequest::Defer(&mut deferred),
        )?;
        Ok(Some(FamilySolve {
            result,
            layout,
            origins: pool.origins,
            deferred,
        }))
    }

    fn estimate_firmware(
        &self,
        family: &LookId,
        look: &Look,
        remaining: &mut f64,
    ) -> Result<FirmwareEstimate> {
        let mut estimate = FirmwareEstimate::default();
        let pool = self.pool(family, true);
        if pool.images.is_empty() {
            return Ok(estimate);
        }
        let references: BTreeMap<_, _> = self
            .input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .filter_map(|realization| {
                realization
                    .firmware_reference(self.options)
                    .map(|reference| (&realization.id, reference))
            })
            .collect();
        let is_free = |key: &FamilyFirmwareId| {
            references
                .get(&key.realization)
                .is_some_and(|reference| reference != &key.firmware)
        };
        if !pool.firmware.iter().any(is_free) {
            return Ok(estimate);
        }
        let offsets = estimate_firmware(
            look,
            &pool.images,
            &pool.rows,
            &pool.firmware,
            &pool.clips,
            self.sigma,
            self.contributors,
            &self.options.fit,
            self.options.firmware_prior_sd,
            remaining,
            is_free,
        )?;
        for (key, offset) in offsets {
            let previous = self.firmware.get(&key).copied().unwrap_or([0.0; 2]);
            if offset == previous {
                continue;
            }
            let feasible = firmware_offset_feasible(
                look,
                &pool.images,
                &pool.rows,
                &pool.firmware,
                &key,
                offset,
                pool.nominal_clip.unwrap_or(0.03),
                &self.options.fit,
                &sigma_pairs(self.contributors, self.sigma),
                remaining,
                &mut estimate.evaluations,
            )?;
            if feasible {
                estimate.accepted.push((key, offset));
            }
        }
        Ok(estimate)
    }

    fn bind_probes(
        &self,
        family: &FamilyData,
        result: &fit::LookOnlyResult,
        theta: Option<&[f64]>,
        historical_endpoint: bool,
        lambdas: Option<StageLambdas>,
        moments: &[crate::uncertainty::JointProbeMoment],
    ) -> Result<Option<ProbeBinding>> {
        let pool = self.pool(&family.target.family, false);
        if pool.images.is_empty() {
            return Ok(None);
        }
        tracing::info!(images = pool.images.len(), "family probe binding started");
        let options = &self.options.fit;
        let problem = Problem::new_with_rows(&pool.images, &pool.rows, options)?;
        let nuisances = pool_nuisances(&pool, self.realization_states);
        let lambdas = lambdas.unwrap_or(options.initial_lambdas);
        let params = fit::seed_look_only_params(
            &problem,
            options,
            Some(&result.look),
            if historical_endpoint {
                result.clip_k
            } else {
                REFERENCE_CLIP_K
            },
            &pool.rows,
            theta,
            Some(&nuisances),
            &sigma_pairs(self.contributors, self.sigma),
        )?;
        let (mut probes, density, output_space) = fit::bind_joint_probes(
            &problem,
            &params,
            &lambdas,
            moments,
            family.previous_support.as_ref(),
            options,
            pool.images
                .iter()
                .any(|image| {
                    image.capture_id.is_some_and(|id| {
                        self.options.pinned_captures.iter().any(|pin| pin.id == id)
                    })
                })
                .then_some(self.options.pinned_origin_sd),
            (!historical_endpoint).then_some(looklab_model::output::REFERENCE_OUTPUT_PIN.space()),
        )?;
        // The look-only parent fit is complete; its sample/hessian
        // working set is not an input to the held-out refits.
        drop(problem);
        drop(params);
        drop(nuisances);
        let mut holdout_measurements = HoldoutMeasurements::default();
        let held_out = if self.options.body_pin.fixed() && !historical_endpoint {
            let mut sigma = self.options.pinned_sigma.clone();
            sigma.extend(sigma_pairs(self.contributors, self.sigma));
            let sigma: Vec<_> = sigma.into_iter().collect();
            let pin = crate::model_error::ConditionalHoldout {
                sigma: &sigma,
                lambdas,
            };
            let (cohort, transfer, cohort_error) =
                self.measure_holdouts(family, &pool, &result.look, result.clip_k, &pin);
            holdout_measurements.transfer = transfer.map(|discrepancy| TransferMeasurement {
                discrepancy,
                calibration: TransferCalibration::CohortPinned,
            });
            let cohort = cohort.and_then(|cohort| {
                let has_evidence = cohort.field.evidence.iter().any(|&evidence| evidence);
                let result = if let Some(error) = cohort_error {
                    Err(error)
                } else {
                    if has_evidence {
                        crate::model_error::apply_model_error(
                            &mut probes,
                            &cohort.field,
                            &result.look,
                            &density,
                            output_space,
                            options,
                            REFERENCE_CLIP_K,
                            family.previous_support.as_ref(),
                        );
                    } else {
                        clear_published_support(&mut probes);
                    }
                    Ok(if has_evidence {
                        HeldOutEvidence::AppliedConditional
                    } else {
                        HeldOutEvidence::Unavailable
                    })
                };
                holdout_measurements.cohort = Some(cohort);
                result
            });
            match cohort {
                Ok(evidence) => Ok(evidence),
                Err(FitError::HeldOutRefitNotConverged) => {
                    for probe in &mut probes.probes {
                        probe.supported_sigma = false;
                        probe.supported_density = false;
                        probe.supported_clusters = false;
                        probe.supported_bias = false;
                    }
                    clear_published_support(&mut probes);
                    Ok(HeldOutEvidence::RefitNotConverged)
                }
                Err(error) => {
                    clear_published_support(&mut probes);
                    Err(error)
                }
            }
        } else {
            apply_family_model_error(
                &mut probes,
                &pool,
                &result.look,
                &density,
                output_space,
                options,
                result.clip_k,
                historical_endpoint,
                family.previous_support.as_ref(),
            )
        };
        Ok(Some(ProbeBinding {
            probes,
            density,
            output_space,
            held_out,
            holdout_measurements,
        }))
    }
}

/// Held-out model-error evidence behind one family's published probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HeldOutEvidence {
    Applied,
    /// No held-out model-error term is attached to the probes.
    Unavailable,
    /// A held-out refit did not converge; every support cause is cleared.
    RefitNotConverged,
    /// Model error conditional on calibration, not independent qualification evidence.
    AppliedConditional,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct HoldoutMeasurements {
    pub cohort: Option<crate::model_error::HoldoutDiscrepancy>,
    pub transfer: Option<TransferMeasurement>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferCalibration {
    CohortPinned,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TransferMeasurement {
    pub discrepancy: crate::model_error::HoldoutDiscrepancy,
    pub calibration: TransferCalibration,
}

/// Adds the held-out model-error term and its evidence cause to a family's probes
/// (docs/02 §5). Missing or failed held-out evidence publishes all-unsupported.
#[allow(clippy::too_many_arguments)]
fn apply_family_model_error(
    probes: &mut ProbeUncertainty,
    pool: &FamilyPool<'_>,
    look: &Look,
    density: &Density,
    space: RgbSpace,
    options: &FitOptions,
    clip_k: f64,
    historical_endpoint: bool,
    previous: Option<&PreviousSupport>,
) -> Result<HeldOutEvidence> {
    let field = if historical_endpoint {
        crate::model_error::estimate_model_error(&pool.images, &pool.groups, None, options, clip_k)
    } else {
        crate::model_error::estimate_family_model_error(
            &pool.images,
            &pool.groups,
            options,
            clip_k,
            &pool.rows,
        )
    };
    match field {
        Ok(field) => {
            crate::model_error::apply_model_error(
                probes,
                &field,
                look,
                density,
                space,
                options,
                if historical_endpoint {
                    clip_k
                } else {
                    REFERENCE_CLIP_K
                },
                previous,
            );
            tracing::info!(outcome = "applied", "family model error");
            Ok(HeldOutEvidence::Applied)
        }
        Err(FitError::NoModelErrorEvidence) => {
            clear_published_support(probes);
            tracing::info!(outcome = "no-evidence", "family model error");
            Ok(HeldOutEvidence::Unavailable)
        }
        Err(FitError::HeldOutRefitNotConverged) => {
            for probe in &mut probes.probes {
                probe.supported_sigma = false;
                probe.supported_density = false;
                probe.supported_clusters = false;
                probe.supported_bias = false;
            }
            clear_published_support(probes);
            tracing::info!(outcome = "refit-not-converged", "family model error");
            Ok(HeldOutEvidence::RefitNotConverged)
        }
        Err(error) => {
            clear_published_support(probes);
            tracing::info!(outcome = "error", %error, "family model error");
            Err(error)
        }
    }
}

/// A mask that did not pass the estimator never publishes support.
fn clear_published_support(probes: &mut ProbeUncertainty) {
    for probe in &mut probes.probes {
        probe.supported_evidence = false;
        probe.supported = false;
    }
    probes.supported_fraction = 0.0;
}

#[allow(clippy::too_many_arguments)]
fn estimate_firmware(
    base_look: &Look,
    pool: &[FitImage],
    rows: &[RowModel<'_>],
    firmware: &[FamilyFirmwareId],
    clips: &[f64],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &FitOptions,
    firmware_prior_sd: [f64; FIRMWARE_PARAMETERS],
    remaining: &mut f64,
    is_free: impl Fn(&FamilyFirmwareId) -> bool,
) -> Result<Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>> {
    if pool.is_empty() {
        return Ok(Vec::new());
    }
    // The estimator reads the same retained rows as the conditional Look solve. Eligibility
    // uses the authoritative transform and hint, not the body-modified pool state.
    let Ok(problem) = Problem::new_with_rows(pool, rows, options) else {
        return Ok(Vec::new());
    };
    let samples = problem
        .samples
        .iter()
        .filter(|sample| is_free(&firmware[sample.image as usize]))
        .count() as f64;
    if *remaining < samples {
        return Ok(Vec::new());
    }
    *remaining -= samples;
    let layout = problem.layout.clone();
    // The estimate is a step from the kept per-image offset, so linearise there.
    let shifted: Vec<Option<Look>> = problem
        .firmware
        .iter()
        .zip(firmware)
        .map(|(offset, key)| is_free(key).then(|| firmware_look(base_look, *offset)))
        .collect();
    let mut blocks: BTreeMap<FamilyFirmwareId, ([[f64; 2]; 2], [f64; 2])> = BTreeMap::new();
    let mut current_offsets: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]> =
        BTreeMap::new();
    let mut jac = Jac::default();
    for sample in &problem.samples {
        let index = sample.image as usize;
        let Some(shifted) = &shifted[index] else {
            continue;
        };
        current_offsets
            .entry(firmware[index].clone())
            .or_insert(problem.firmware[index]);
        let context = ImageCtx {
            transform: pool[index].transform,
            a0: pool[index].transform,
            space: problem.images[index].space,
            exposure_scale: libm::pow(2.0, pool[index].exposure_hint),
            wb_r: 1.0,
            wb_b: 1.0,
            tone_clamp: [crate::predict::ToneClamp::Interior; TONE_COEFS],
        };
        let columns = ColumnMap::default();
        let mut evaluated = evaluate_sample(
            shifted,
            &layout,
            &context,
            &columns,
            sample.rgb,
            clips[index],
            &[],
            &sample.target,
            &mut jac,
        );
        require_feasible_projection(&evaluated, "firmware estimate")?;
        let contributor = contributor_index(contributors, pool[index].contributor);
        let weight = match sample.observation.slab() {
            Some(slab) => {
                if crate::observation::apply(
                    slab,
                    sample.weight,
                    libm::exp(sigma[contributor]),
                    options.nu,
                    &mut evaluated,
                    &mut jac,
                    None,
                )
                .is_none()
                {
                    continue;
                }
                sample.weight
            }
            None => {
                let residual = evaluated.residual;
                let squared = residual[0] * residual[0]
                    + residual[1] * residual[1]
                    + residual[2] * residual[2];
                let variance = libm::exp(2.0 * sigma[contributor]);
                let alpha = (options.nu + 3.0) / (options.nu * variance + squared);
                sample.weight * alpha
            }
        };
        let residual = evaluated.residual;
        let mut basis = [[0.0_f64; 3]; FIRMWARE_PARAMETERS];
        for (column, value) in jac.cols.iter().zip(jac.derivs.iter()) {
            let column = *column as usize;
            if column == layout.tone_c0 {
                for channel in 0..3 {
                    basis[0][channel] += value[channel];
                }
            } else if layout.g.contains(&column) {
                for channel in 0..3 {
                    basis[1][channel] += value[channel];
                }
            }
        }
        let mut derivative = [0.0_f64; FIRMWARE_PARAMETERS];
        for (index, row) in basis.iter().enumerate() {
            for channel in 0..3 {
                derivative[index] += row[channel] * residual[channel];
            }
        }
        let entry = blocks
            .entry(firmware[index].clone())
            .or_insert(([[0.0; 2]; 2], [0.0; 2]));
        for a in 0..2 {
            entry.1[a] += weight * derivative[a];
            for b in 0..2 {
                let mut dot = 0.0;
                for channel in 0..3 {
                    dot += basis[a][channel] * basis[b][channel];
                }
                entry.0[a][b] += weight * dot;
            }
        }
    }
    let mut out = Vec::new();
    for (id, (hessian, gradient)) in blocks {
        let mut matrix = hessian;
        let current = current_offsets.get(&id).copied().unwrap_or([0.0; 2]);
        let mut rhs = [-gradient[0], -gradient[1]];
        for a in 0..2 {
            for b in 0..2 {
                rhs[a] += hessian[a][b] * current[b];
            }
        }
        for (index, sd) in firmware_prior_sd.iter().enumerate() {
            matrix[index][index] += 1.0 / (sd * sd);
        }
        if let Some(solution) = solve_2x2(matrix, rhs) {
            out.push((id, solution));
        }
    }
    Ok(out)
}

/// Whether `offset` keeps every retained row tagged with `id` inside the evaluator domain.
#[allow(clippy::too_many_arguments)]
fn firmware_offset_feasible(
    look: &Look,
    images: &[FitImage],
    rows: &[RowModel<'_>],
    firmware: &[FamilyFirmwareId],
    id: &FamilyFirmwareId,
    offset: [f64; FIRMWARE_PARAMETERS],
    clip_k: f64,
    options: &FitOptions,
    sigma: &[(ContributorId, f64)],
    remaining: &mut f64,
    evaluations: &mut usize,
) -> Result<bool> {
    #[cfg(test)]
    if std::env::var_os("LOOKLAB_HIER_NO_FIRMWARE_TRIAL").is_some() {
        return Ok(true);
    }
    let mut candidate: Vec<RowModel<'_>> = rows.to_vec();
    for (row, tag) in candidate.iter_mut().zip(firmware) {
        if tag == id {
            row.firmware = offset;
        }
    }
    let feasible = fit::look_rows_feasible(
        images,
        &candidate,
        clip_k,
        look,
        options,
        sigma,
        &[],
        remaining,
        evaluations,
    );
    if crate::fit::fit_diag() {
        eprintln!("hier firmware trial {id:?} offset {offset:?} feasible {feasible:?}");
    }
    feasible
}

fn solve_2x2(matrix: [[f64; 2]; 2], rhs: [f64; 2]) -> Option<[f64; 2]> {
    let determinant = matrix[0][0] * matrix[1][1] - matrix[0][1] * matrix[1][0];
    if determinant.abs() < 1e-18 {
        return None;
    }
    Some([
        (matrix[1][1] * rhs[0] - matrix[0][1] * rhs[1]) / determinant,
        (matrix[0][0] * rhs[1] - matrix[1][0] * rhs[0]) / determinant,
    ])
}

fn contributors_of(bodies: &[BodyData]) -> Vec<ContributorId> {
    let mut contributors = Vec::new();
    for body in bodies {
        for realization in &body.realizations {
            for tag in &realization.images {
                let id = tag.image.contributor;
                if !contributors.contains(&id) {
                    contributors.push(id);
                }
            }
        }
    }
    contributors
}

fn initial_sigma(contributors: &[ContributorId]) -> Vec<f64> {
    vec![libm::log(1.5); contributors.len()]
}

fn sigma_pairs(contributors: &[ContributorId], sigma: &[f64]) -> Vec<(ContributorId, f64)> {
    contributors
        .iter()
        .copied()
        .zip(sigma.iter().copied())
        .collect()
}

fn state_indices(bodies: &[BodyData]) -> Vec<Vec<usize>> {
    let mut next = 0usize;
    bodies
        .iter()
        .map(|body| {
            body.realizations
                .iter()
                .map(|_| {
                    let index = next;
                    next += 1;
                    index
                })
                .collect()
        })
        .collect()
}

fn components(bodies: &[BodyData], options: &FitOptions) -> Vec<Vec<usize>> {
    let n = bodies.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], index: usize) -> usize {
        let mut root = index;
        while parent[root] != root {
            root = parent[root];
        }
        let mut current = index;
        while parent[current] != current {
            let next = parent[current];
            parent[current] = root;
            current = next;
        }
        root
    }
    let mut by_family: BTreeMap<LookId, usize> = BTreeMap::new();
    for (index, body) in bodies.iter().enumerate() {
        for realization in &body.realizations {
            if !realization
                .images
                .iter()
                .any(|tag| scoped::has_native_mass(tag, options))
            {
                continue;
            }
            match by_family.get(&realization.target.family) {
                Some(first) => {
                    let a = find(&mut parent, *first);
                    let b = find(&mut parent, index);
                    if a != b {
                        parent[a] = b;
                    }
                }
                None => {
                    by_family.insert(realization.target.family.clone(), index);
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for index in 0..n {
        let root = find(&mut parent, index);
        groups.entry(root).or_default().push(index);
    }
    groups.into_values().collect()
}

fn designated_body(bodies: &[BodyData], members: &[usize], options: &FitOptions) -> usize {
    let anchored: Vec<usize> = members
        .iter()
        .copied()
        .filter(|index| bodies[*index].anchored())
        .collect();
    let candidates = if anchored.is_empty() {
        members
    } else {
        &anchored
    };
    candidates
        .iter()
        .copied()
        .max_by_key(|index| (bodies[*index].native_samples(options), usize::MAX - *index))
        .unwrap_or(members[0])
}

fn gauge_bindings(
    bodies: &[BodyData],
    groups: &[Vec<usize>],
    persisted: &[ComponentGauge],
    scopes: &[GaugeScope],
    options: &FitOptions,
) -> Result<Vec<GaugeBinding>> {
    let known = |body: &looklab_body::BodyId| {
        bodies
            .iter()
            .any(|candidate| candidate.id.as_str() == body.as_str())
    };
    for gauge in persisted {
        if !known(&gauge.designated) {
            return Err(FitError::MissingGauge(format!(
                "persisted gauge designates absent body {}",
                gauge.designated.as_str()
            )));
        }
    }
    for scope in scopes {
        if !known(&scope.gauge.designated) {
            return Err(FitError::MissingGauge(format!(
                "gauge scope designates absent body {}",
                scope.gauge.designated.as_str()
            )));
        }
    }
    let mut bindings = Vec::new();
    for members in groups {
        let found = persisted.iter().find(|gauge| {
            members
                .iter()
                .any(|index| bodies[*index].id.as_str() == gauge.designated.as_str())
        });
        let binding = match found {
            Some(gauge) => GaugeBinding {
                gauge: gauge.clone(),
                persisted: true,
            },
            None => {
                let scope_members = scopes.iter().any(|scope| {
                    scope.bodies.iter().any(|scope_body| {
                        members
                            .iter()
                            .any(|index| bodies[*index].id.as_str() == scope_body.as_str())
                    })
                });
                if scope_members {
                    return Err(FitError::MissingGauge(format!(
                        "persisted gauge reference left component [{}]",
                        members
                            .iter()
                            .map(|index| bodies[*index].id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
                let chosen = designated_body(bodies, members, options);
                GaugeBinding {
                    gauge: ComponentGauge {
                        designated: looklab_body::BodyId::new(bodies[chosen].id.as_str())
                            .map_err(|error| FitError::Hierarchy(format!("gauge body: {error}")))?,
                        exposure_mode: bodies[chosen].default_mode,
                        wb_mode: bodies[chosen].default_wb_mode,
                        anchored_delta: members.iter().any(|index| bodies[*index].anchored()),
                    },
                    persisted: false,
                }
            }
        };
        bindings.push(binding);
    }
    Ok(bindings)
}

fn designated_bodies(bodies: &[BodyData], gauges: &[ComponentGauge]) -> Vec<bool> {
    let mut designated = vec![false; bodies.len()];
    for gauge in gauges {
        for (index, body) in bodies.iter().enumerate() {
            if body.id.as_str() == gauge.designated.as_str() {
                designated[index] = true;
            }
        }
    }
    designated
}

fn body_parameters(body: &BodyData, state: &BodyState) -> BodyParameters {
    let mut modes: Vec<ExposureModeId> = state.xi.iter().map(|(mode, _)| *mode).collect();
    modes.sort();
    modes.dedup();
    let exposure = modes
        .iter()
        .map(|mode| ExposureOffset {
            mode: *mode,
            offset: state.xi(*mode),
        })
        .collect();
    let mut classes: Vec<WbModeClass> = state.omega.iter().map(|(class, _)| *class).collect();
    classes.sort();
    classes.dedup();
    let wb = classes
        .iter()
        .map(|class| (*class, state.omega(*class)))
        .collect();
    BodyParameters {
        id: body.id.clone(),
        transform: body
            .transform
            .with_delta(state.delta, body.transform.covariance()),
        exposure,
        wb,
    }
}

fn realization_sample_counts(
    realization: &RealizationData,
    state: &RealizationState,
    stage: FitStage,
    options: &HierOptions,
) -> looklab_schema::FitSampleCounts {
    let mut used = 0;
    let mut excluded = 0;
    for (index, tag) in realization.images.iter().enumerate() {
        if stage == FitStage::Native && tag.image.intent != ImageIntent::Native {
            continue;
        }
        if state
            .local_firmware
            .as_ref()
            .is_some_and(|local| !local.offsets.contains_key(&tag.firmware))
            || (stage == FitStage::Published && !local_recipe_supported(realization, state, tag))
        {
            continue;
        }
        if let Some(eligibility) = state
            .pinned_look_exclusions
            .get(index)
            .and_then(Option::as_ref)
        {
            used += eligibility.record.used;
            excluded += eligibility.record.excluded.samples;
            continue;
        }
        let counts = crate::problem::retained_sample_counts(
            &tag.image,
            tag.image.stage_weights.body(stage),
            state
                .pinned_look_exclusions
                .get(index)
                .and_then(Option::as_ref)
                .map_or(&[], |eligibility| eligibility.rows.as_slice()),
            &options.fit,
        );
        used += counts.used;
        excluded += counts.excluded.samples;
    }
    looklab_schema::FitSampleCounts::pinned_look_domain(used, excluded)
}

fn realization_parameters(
    realization: &RealizationData,
    state: &RealizationState,
    recipe_fitted: bool,
    options: &HierOptions,
) -> RealizationParameters {
    let native_not_fitted = stage_not_fitted(realization, state, ImageIntent::Native)
        .then_some(looklab_schema::NotFittedReason::NoUsableCapture);
    let has_recipe = realization
        .images
        .iter()
        .any(|image| image.image.intent == ImageIntent::Recipe);
    let not_fitted = if has_recipe {
        recipe_not_fitted(realization, state)
            .then_some(looklab_schema::NotFittedReason::NoUsableCapture)
    } else {
        native_not_fitted
    };
    let recipe_fitted = recipe_fitted && has_recipe && not_fitted.is_none();
    let images = realization
        .images
        .iter()
        .enumerate()
        .map(|(index, tag)| {
            let nuisance = state.nuisances.get(index).copied().unwrap_or([0.0; 3]);
            ImageNuisances {
                exposure: nuisance[0],
                wb_log_r: nuisance[1],
                wb_log_b: nuisance[2],
                exposure_mode: tag.image.exposure_mode,
                contributor: tag.image.contributor,
                weight: tag.image.trust_weight,
            }
        })
        .collect();
    let mut captures = BTreeMap::new();
    for (index, tag) in realization.images.iter().enumerate() {
        if (!recipe_fitted && tag.image.intent != ImageIntent::Native)
            || state
                .local_firmware
                .as_ref()
                .is_some_and(|local| !local.offsets.contains_key(&tag.firmware))
            || (recipe_fitted && !local_recipe_supported(realization, state, tag))
            || tag.image.capture_id.is_none()
            || state
                .pinned_look_exclusions
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|eligibility| eligibility.record.unusable.is_some())
        {
            continue;
        }
        let id = tag.image.capture_id.expect("capture identity");
        let values = state.nuisances[index];
        captures.entry(id).or_insert(RealizationCaptureNuisance {
            id,
            exposure: values[0],
            wb_log_r: values[1],
            wb_log_b: values[2],
        });
    }
    let mut model = state.response.clone();
    if let Some(model) = &mut model {
        use looklab_model::realization::EvidenceKind;
        for support in &mut model.support.controls {
            for evidence in &mut support.evidence {
                if realization.images.iter().any(|tag| {
                    tag.image.settings.get(&support.key) == Some(&evidence.value)
                        && tag.image.capture_id.is_some_and(|id| {
                            options.pinned_captures.iter().any(|pin| pin.id == id)
                        })
                }) {
                    evidence.kind = EvidenceKind::Pinned;
                }
            }
        }
    }
    let native_sample_counts =
        realization_sample_counts(realization, state, FitStage::Native, options);
    let sample_counts = if recipe_fitted {
        realization_sample_counts(realization, state, FitStage::Published, options)
    } else {
        native_sample_counts
    };
    RealizationParameters {
        id: realization.id.clone(),
        target: realization.target.clone(),
        firmware_reference: match &state.local_firmware {
            Some(local) => local.reference.clone(),
            None => realization.firmware_reference(options),
        },
        clip_k: state.clip,
        images,
        captures: captures.into_values().collect(),
        model,
        response_covariance: if recipe_fitted {
            None
        } else {
            state.response_covariance.clone()
        },
        recipe_fitted,
        native_sample_counts,
        sample_counts,
        capture_eligibility: state
            .pinned_look_exclusions
            .iter()
            .flatten()
            .map(|eligibility| eligibility.record.clone())
            .collect(),
        not_fitted,
        native_not_fitted,
        damping: state.damping,
    }
}

fn look_provenance(
    body: &BodyData,
    body_state: &BodyState,
    realization: &RealizationData,
    state: &RealizationState,
) -> LookProvenance {
    let modes: BTreeSet<ExposureModeId> = realization
        .images
        .iter()
        .filter(|tag| tag.image.intent == ImageIntent::Native)
        .map(|tag| tag.image.exposure_mode)
        .collect();
    LookProvenance {
        body: body.id.clone(),
        realization: realization.id.clone(),
        target: realization.target.clone(),
        transform_version: body.transform.version(),
        delta: body_state.delta,
        exposure: modes
            .into_iter()
            .map(|mode| ExposureOffset {
                mode,
                offset: body_state.xi(mode),
            })
            .collect(),
        wb: body_state.omega.clone(),
        clip_k: state.clip,
        model_version: state.response.as_ref().map(|model| model.version),
    }
}

fn look_distance(a: &Look, b: &Look) -> f64 {
    let left = a.coef_vector();
    let right = b.coef_vector();
    if left.len() != right.len() {
        return f64::INFINITY;
    }
    left.iter()
        .zip(right.iter())
        .map(|(x, y)| (x - y).abs())
        .fold(0.0_f64, f64::max)
}

fn body_distance(a: &BodyState, b: &BodyState) -> f64 {
    let mut change = 0.0_f64;
    for (left, right) in a.delta.params().iter().zip(b.delta.params().iter()) {
        change = change.max((left - right).abs());
    }
    for ((_, left), (_, right)) in a.xi.iter().zip(b.xi.iter()) {
        change = change.max((left - right).abs());
    }
    for ((_, left), (_, right)) in a.omega.iter().zip(b.omega.iter()) {
        for channel in 0..2 {
            change = change.max((left[channel] - right[channel]).abs());
        }
    }
    change
}

fn realization_distance(a: &RealizationState, b: &RealizationState) -> f64 {
    let mut change = (a.clip - b.clip).abs();
    for (left, right) in a.nuisances.iter().zip(b.nuisances.iter()) {
        for channel in 0..3 {
            change = change.max((left[channel] - right[channel]).abs());
        }
    }
    for (left, right) in a.coefficients.iter().zip(b.coefficients.iter()) {
        change = change.max((left - right).abs());
    }
    change
}

fn has_recipe(bodies: &[BodyData]) -> bool {
    bodies.iter().any(|body| {
        body.realizations.iter().any(|realization| {
            realization
                .images
                .iter()
                .any(|tag| tag.image.intent == ImageIntent::Recipe)
        })
    })
}

fn validate(input: &HierInput) -> Result<()> {
    if input.bodies.is_empty() || input.families.is_empty() {
        return Err(FitError::NoImages);
    }
    let mut families = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for family in &input.families {
        if !families.insert(family.target.family.clone()) {
            return Err(FitError::Hierarchy(format!(
                "family {} is declared more than once",
                family.target.family
            )));
        }
        targets.insert(family.target.clone());
    }
    for body in &input.bodies {
        if body.realizations.is_empty() {
            return Err(FitError::Hierarchy(format!(
                "body {} has no realizations",
                body.id
            )));
        }
        let mut seen = BTreeSet::new();
        let mut nominal_offsets = BTreeMap::new();
        for realization in &body.realizations {
            if realization.id.body != body.id {
                return Err(FitError::Hierarchy(format!(
                    "realization body {} does not match body {}",
                    realization.id.body, body.id
                )));
            }
            if !families.contains(&realization.target.family) {
                return Err(FitError::Hierarchy(format!(
                    "realization target {} has no declared family",
                    realization.target.family
                )));
            }
            if realization.images.is_empty() {
                return Err(FitError::NoImages);
            }
            for tag in &realization.images {
                let image = &tag.image;
                let previous =
                    nominal_offsets.insert(image.exposure_mode, image.nominal_mode_offset);
                if previous.is_some_and(|previous| previous != image.nominal_mode_offset) {
                    return Err(FitError::Hierarchy(format!(
                        "body {} has inconsistent nominal offsets for mode {}",
                        body.id, image.exposure_mode.0
                    )));
                }
            }
            if !seen.insert((realization.id.clone(), realization.target.clone())) {
                return Err(FitError::Hierarchy(format!(
                    "duplicate realization subject {:?}",
                    realization.id
                )));
            }
        }
    }
    Ok(())
}

fn resume_matches(state: &HierState, input: &HierInput, options: &HierOptions) -> bool {
    state.generation.resumable()
        && state.fingerprint == fingerprint_for_generation(input, options, state.generation)
}

fn fingerprint(input: &HierInput, options: &HierOptions) -> HierFingerprint {
    fingerprint_for_generation(input, options, HierStateGeneration::CURRENT)
}

fn fingerprint_for_generation(
    input: &HierInput,
    options: &HierOptions,
    generation: HierStateGeneration,
) -> HierFingerprint {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for family in &input.families {
        family.target.hash(&mut hasher);
        match &family.mode {
            FamilyMode::Fit => 0u8.hash(&mut hasher),
            FamilyMode::Pinned(_) => 2u8.hash(&mut hasher),
        }
    }
    for body in &input.bodies {
        body.id.hash(&mut hasher);
        format!("{:?}", body.transform).hash(&mut hasher);
        format!("{:?}", body.charts).hash(&mut hasher);
        for realization in &body.realizations {
            realization.id.hash(&mut hasher);
            realization.target.hash(&mut hasher);
            if let Some(model) = &realization.model {
                format!("{:?}", model).hash(&mut hasher);
            }
            realization.images.len().hash(&mut hasher);
            for tag in &realization.images {
                tag.firmware.body.hash(&mut hasher);
                tag.firmware.epoch.get().hash(&mut hasher);
                tag.firmware.version.as_str().hash(&mut hasher);
                tag.wb_mode.hash(&mut hasher);
                let image = &tag.image;
                if generation.0 >= 8 {
                    image.capture_id.hash(&mut hasher);
                }
                image.contributor.hash(&mut hasher);
                image.exposure_mode.hash(&mut hasher);
                image.nominal_mode_offset.ev().to_bits().hash(&mut hasher);
                image.exposure_hint.to_bits().hash(&mut hasher);
                image.trust_weight.to_bits().hash(&mut hasher);
                (image.intent == ImageIntent::Recipe).hash(&mut hasher);
                format!("{:?}", image.settings).hash(&mut hasher);
                format!("{:?}", image.setting_source).hash(&mut hasher);
                format!("{:?}", image.samples.header()).hash(&mut hasher);
                if let Some(group) = image.holdout_group {
                    group.hash(&mut hasher);
                }
                for row in &image.transform.0 {
                    for value in row {
                        value.to_bits().hash(&mut hasher);
                    }
                }
                for sample in image.samples.in_rgb() {
                    for value in sample {
                        value.to_bits().hash(&mut hasher);
                    }
                }
                for sample in image.samples.out_rgb() {
                    for value in sample {
                        value.to_bits().hash(&mut hasher);
                    }
                }
                for value in image.samples.density_w() {
                    value.to_bits().hash(&mut hasher);
                }
                if let Some(trust) = &image.sample_trust {
                    trust.len().hash(&mut hasher);
                    for value in trust.iter() {
                        value.to_bits().hash(&mut hasher);
                    }
                }
                format!("{:?}", image.stage_weights).hash(&mut hasher);
            }
        }
    }
    // Budgets and iteration limits are solver settings: a resume may change them (docs/02 §4).
    let estimand = FitOptions {
        max_sweeps: 0,
        sweep_budget: 0.0,
        ..options.fit
    };
    format!("{estimand:?}").hash(&mut hasher);
    format!("{:?}", options.body_pin).hash(&mut hasher);
    for value in options.firmware_prior_sd {
        value.to_bits().hash(&mut hasher);
    }
    format!("{:?}", options.anchor).hash(&mut hasher);
    format!("{:?}", options.gauges).hash(&mut hasher);
    format!("{:?}", options.gauge_scopes).hash(&mut hasher);
    if generation.0 >= 9 {
        resolved_firmware_references(input, &options.firmware_references)
            .unwrap_or_else(|_| options.firmware_references.clone())
            .hash(&mut hasher);
    }
    if generation.0 >= 14 {
        for scope in &options.local_firmware {
            scope.target.hash(&mut hasher);
            scope.realization.hash(&mut hasher);
        }
    }
    if generation.0 >= 15 && !options.local_firmware.is_empty() {
        "conditional-firmware-regularized-arms".hash(&mut hasher);
    }
    for (id, offset) in &options.firmware {
        id.hash(&mut hasher);
        for value in offset {
            value.to_bits().hash(&mut hasher);
        }
    }
    for (id, value) in &options.pinned_sigma {
        id.hash(&mut hasher);
        value.to_bits().hash(&mut hasher);
    }
    for (target, lambdas) in &options.pinned_lambdas {
        target.hash(&mut hasher);
        format!("{lambdas:?}").hash(&mut hasher);
    }
    for pinned in &options.pinned_native_exposures {
        pinned.target.hash(&mut hasher);
        pinned.realization.hash(&mut hasher);
        pinned.image_index.hash(&mut hasher);
        pinned.weight.to_bits().hash(&mut hasher);
        pinned.exposure.to_bits().hash(&mut hasher);
    }
    if generation.0 >= 13 {
        format!("{:?}", options.native_recipe_fallbacks).hash(&mut hasher);
    }
    if generation.0 >= 8 {
        postcard::to_allocvec(&(
            &options.pinned_captures,
            &options.capture_gauges,
            options.pinned_origin_sd,
        ))
        .expect("capture pins serialize")
        .hash(&mut hasher);
    }
    if !options.reserved_holdouts.is_empty() {
        native_stage::reserved_digest(&options.reserved_holdouts).hash(&mut hasher);
    }
    generation.0.hash(&mut hasher);
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    HierFingerprint(hasher.finish())
}

/// Stationarity evidence recorded in the diagnostics.
struct Certificates {
    family: Option<StationarityReport>,
    body: Option<StationarityReport>,
    native_body: Option<StationarityReport>,
    body_decrement: Option<f64>,
}

fn diagnostics(
    evaluations: usize,
    outer_iterations: usize,
    contributors: &[ContributorId],
    sigma: &[f64],
    converged: bool,
    certificates: Certificates,
    free_families: bool,
) -> HierDiagnostics {
    let Certificates {
        family: family_certificate,
        body: body_certificate,
        native_body: native_body_certificate,
        body_decrement,
    } = certificates;
    let mut limitations = Vec::new();
    if !converged {
        limitations.push(HierLimitation::NotConverged);
    }
    if free_families {
        match family_certificate {
            None => limitations.push(HierLimitation::NoFamilyCertificate),
            Some(report) if !report.certificate.is_certified_stationary() => {
                limitations.push(HierLimitation::FamilyNotStationary);
            }
            Some(_) => {}
        }
        limitations.push(HierLimitation::NominalClipForProbeUncertainty);
    }
    if body_certificate.is_none() && native_body_certificate.is_none() {
        limitations.push(HierLimitation::BodyCertificateUnavailable);
    }
    if body_certificate.is_some_and(|report| !report.certificate.is_certified_stationary()) {
        limitations.push(HierLimitation::BodyNotStationary);
    }
    if native_body_certificate.is_some_and(|report| !report.certificate.is_certified_stationary()) {
        limitations.push(HierLimitation::NativeBodyNotStationary);
    }
    HierDiagnostics {
        evaluations,
        outer_iterations,
        sigma_v: contributors
            .iter()
            .zip(sigma.iter())
            .map(|(id, log)| (*id, libm::exp(*log)))
            .collect(),
        converged,
        family_certificate,
        body_certificate,
        native_body_certificate,
        body_decrement,
        limitations,
        sample_exclusions: Vec::new(),
        not_fitted: None,
        native_not_fitted: None,
    }
}

/// Estimated offsets only: a version without a coordinate has no value (docs/02 §4.2).
fn family_firmware_offsets(
    tags: &[FamilyFirmwareId],
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
) -> Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])> {
    tags.iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|id| firmware.get(id).map(|offset| (id.clone(), *offset)))
        .collect()
}

/// The family path's arms. Each member realization's non-reference arms get the conditional
/// path's unit, matched-support and rank rules through
/// [`conditional_firmware::assess_member_arms`], at the certified endpoint with the family Look,
/// the body and every other realization held (docs/02 §4.2). A held reference with no row in
/// the pool is still the table's structural zero.
fn family_firmware_arms(
    family: &LookId,
    pool: &FamilyPool<'_>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    bodies: &[BodyData],
    endpoint: &conditional_firmware::FamilyEndpoint<'_>,
    options: &HierOptions,
    remaining: &mut f64,
) -> Result<Vec<(FamilyFirmwareId, FirmwareArm)>> {
    use looklab_schema::NotEstimatedReason;
    let references: BTreeMap<&BodyRealizationId, FirmwareId> = bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .filter_map(|realization| {
            realization
                .firmware_reference(options)
                .map(|reference| (&realization.id, reference))
        })
        .collect();
    let mut rows = BTreeMap::<&FamilyFirmwareId, u64>::new();
    if !pool.images.is_empty() {
        let problem = Problem::new_with_rows(&pool.images, &pool.rows, &options.fit)?;
        for sample in problem.samples.iter().filter(|sample| sample.weight > 0.0) {
            *rows
                .entry(&pool.firmware[sample.image as usize])
                .or_default() += 1;
        }
    }
    let estimated = |key: &FamilyFirmwareId| {
        references.get(&key.realization) != Some(&key.firmware)
            && rows.get(key).is_some_and(|weighted| *weighted > 0)
            && firmware.contains_key(key)
    };
    let mut entries = BTreeMap::new();
    for (body_index, body) in bodies.iter().enumerate() {
        for (realization_index, realization) in body.realizations.iter().enumerate() {
            let Some(reference) = references.get(&realization.id) else {
                continue;
            };
            if &realization.target.family != family
                || !pool
                    .firmware
                    .iter()
                    .any(|key| key.realization == realization.id && estimated(key))
            {
                continue;
            }
            for entry in conditional_firmware::assess_member_arms(
                endpoint,
                body,
                body_index,
                realization_index,
                reference,
                firmware,
                options,
                remaining,
            )? {
                entries.insert(realization.firmware_key(&entry.firmware), entry);
            }
        }
    }
    let mut arms: Vec<_> = pool
        .firmware
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|key| {
            let weighted = rows.get(key).copied().unwrap_or(0);
            let arm = if references.get(&key.realization) == Some(&key.firmware) {
                FirmwareArm::Reference
            } else if weighted == 0 {
                FirmwareArm::NotEstimated(NotEstimatedReason::NoRowWeight)
            } else if let Some(offset) = firmware.get(key) {
                let entry = entries.get(key).ok_or_else(|| {
                    FitError::Hierarchy("family firmware arm without its assessment".to_owned())
                })?;
                FirmwareArm::Estimated {
                    offset: *offset,
                    evidence: entry.evidence(weighted),
                }
            } else {
                // No reference anchors the arm, or no estimate was ever accepted: it stayed at
                // the reference composition.
                FirmwareArm::NotEstimated(NotEstimatedReason::NoFreeArm)
            };
            Ok((key.clone(), arm))
        })
        .collect::<Result<_>>()?;
    for realization in bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .filter(|realization| &realization.target.family == family)
    {
        let tabled = |reference: bool| {
            arms.iter().any(|(key, arm)| {
                key.realization == realization.id
                    && (!reference || matches!(arm, FirmwareArm::Reference))
            })
        };
        if let Some(reference) = references.get(&realization.id)
            && tabled(false)
            && !tabled(true)
        {
            arms.push((realization.firmware_key(reference), FirmwareArm::Reference));
        }
    }
    Ok(arms)
}

#[cfg(feature = "replay")]
mod firmware_reference_serde {
    use super::*;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        value: &BTreeMap<BodyRealizationId, FirmwareId>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        value.iter().collect::<Vec<_>>().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<BTreeMap<BodyRealizationId, FirmwareId>, D::Error> {
        Vec::deserialize(deserializer).map(|pairs: Vec<_>| pairs.into_iter().collect())
    }
}

fn anchor_firmware(
    input: &HierInput,
    options: &HierOptions,
    firmware: &mut BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
) {
    for realization in input.bodies.iter().flat_map(|body| &body.realizations) {
        let reference = realization.firmware_reference(options);
        for tag in &realization.images {
            let key = realization.firmware_key(&tag.firmware);
            let offset = firmware.entry(key).or_insert([0.0; FIRMWARE_PARAMETERS]);
            if reference
                .as_ref()
                .is_none_or(|reference| reference == &tag.firmware)
            {
                *offset = [0.0; FIRMWARE_PARAMETERS];
            }
        }
    }
}

fn family_designated(
    bodies: &[BodyData],
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    family: &LookId,
) -> Option<String> {
    groups
        .iter()
        .zip(gauges)
        .find(|(members, _)| {
            members.iter().any(|index| {
                bodies[*index].realizations.iter().any(|realization| {
                    &realization.target.family == family
                        && realization
                            .images
                            .iter()
                            .any(|tag| tag.image.intent == ImageIntent::Native)
                })
            })
        })
        .map(|(_, gauge)| gauge.designated.as_str().to_owned())
}

/// Solver state restored from a resume snapshot.
struct ResumeTargets<'a> {
    body_states: &'a mut [BodyState],
    realization_states: &'a mut [RealizationState],
    sigma: &'a mut [f64],
    firmware: &'a mut BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    family_theta: &'a mut BTreeMap<LookId, Vec<f64>>,
    family_lambdas: &'a mut BTreeMap<LookId, StageLambdas>,
    family_final_state: &'a mut BTreeMap<LookId, FinalStageState>,
}

fn resume_states(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    state: &HierState,
    targets: ResumeTargets<'_>,
) {
    let ResumeTargets {
        body_states,
        realization_states,
        sigma,
        firmware,
        family_theta,
        family_lambdas,
        family_final_state,
    } = targets;
    for resume in &state.bodies {
        if let Some(index) = input.bodies.iter().position(|body| body.id == resume.id) {
            body_states[index] = BodyState::from_warm(&resume.state);
        }
    }
    for resume in &state.realizations {
        for (body_index, body) in input.bodies.iter().enumerate() {
            if let Some(realization_index) = body.realizations.iter().position(|realization| {
                realization.id == resume.id && realization.target == resume.target
            }) {
                let state_index = state_indices[body_index][realization_index];
                realization_states[state_index] = RealizationState::from_warm(
                    &resume.state,
                    &body.realizations[realization_index],
                );
                realization_states[state_index].pinned_look_exclusions =
                    resume.pinned_look_exclusions.clone();
            }
        }
    }
    // Generation 7 introduced bounded Look coordinates.
    let upgrade_look = state.generation.0 < 7;
    for resume in &state.families {
        let mut theta = resume.theta.clone();
        if upgrade_look {
            Layout::upgrade_legacy_look(&mut theta);
        }
        family_theta.insert(resume.target.family.clone(), theta);
        family_lambdas.insert(resume.target.family.clone(), resume.lambdas);
        if state.generation.resumable()
            && let Some(final_state) = resume.final_state
        {
            family_final_state.insert(resume.target.family.clone(), final_state);
        }
    }
    for (index, (_, variance)) in state.sigma.iter().enumerate() {
        if index < sigma.len() {
            sigma[index] = libm::log((*variance).max(1e-6));
        }
    }
    firmware.clear();
    firmware.extend(state.firmware.iter().cloned());
}

fn apply_body_pin(
    input: &HierInput,
    options: &HierOptions,
    body_states: &mut [BodyState],
) -> Result<()> {
    let Some(resumes) = options.body_pin.resumes() else {
        return Ok(());
    };
    for resume in resumes {
        let Some(index) = input.bodies.iter().position(|body| body.id == resume.id) else {
            return Err(FitError::Hierarchy(format!(
                "pinned body {} is absent",
                resume.id
            )));
        };
        body_states[index] = BodyState::from_warm(&resume.state);
    }
    for body in &input.bodies {
        if !resumes.iter().any(|resume| resume.id == body.id) {
            return Err(FitError::Hierarchy(format!(
                "body {} has no pinned body state",
                body.id
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_state(
    fingerprint: HierFingerprint,
    outer_iterations: usize,
    input: &HierInput,
    native_body_states: &[BodyState],
    native_realization_states: &[RealizationState],
    published_body_states: &[BodyState],
    published_realization_states: &[RealizationState],
    recipe_fitted: bool,
    family_results: &BTreeMap<LookId, NativeFamily>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    contributors: &[ContributorId],
    sigma: &[f64],
    body_decrement: Option<f64>,
    families_certified: bool,
    joint: Vec<FinalStageState>,
    converged: bool,
) -> HierState {
    let mut bodies = Vec::new();
    let mut published_bodies = Vec::new();
    for (index, body) in input.bodies.iter().enumerate() {
        bodies.push(BodyResume {
            id: body.id.clone(),
            state: native_body_states[index].to_warm(),
        });
        published_bodies.push(BodyResume {
            id: body.id.clone(),
            state: published_body_states[index].to_warm(),
        });
    }
    let mut realizations = Vec::new();
    let mut published_realizations = Vec::new();
    let mut state_index = 0usize;
    for body in &input.bodies {
        for realization in &body.realizations {
            realizations.push(RealizationResume {
                id: realization.id.clone(),
                target: realization.target.clone(),
                state: native_realization_states[state_index].to_warm(realization),
                recipe_fitted: false,
                pinned_look_exclusions: native_realization_states[state_index]
                    .pinned_look_exclusions
                    .clone(),
            });
            published_realizations.push(RealizationResume {
                id: realization.id.clone(),
                target: realization.target.clone(),
                state: published_realization_states[state_index].to_warm(realization),
                recipe_fitted: recipe_fitted
                    && realization
                        .images
                        .iter()
                        .any(|image| image.image.intent == ImageIntent::Recipe)
                    && !recipe_not_fitted(realization, &published_realization_states[state_index]),
                pinned_look_exclusions: published_realization_states[state_index]
                    .pinned_look_exclusions
                    .clone(),
            });
            state_index += 1;
        }
    }
    let families = family_results
        .iter()
        .map(|(family, result)| FamilyResume {
            target: FamilyTargetId {
                family: family.clone(),
                version: input
                    .families
                    .iter()
                    .find(|candidate| &candidate.target.family == family)
                    .map_or_else(
                        || {
                            looklab_schema::TargetVersion::new(1)
                                .expect("one is a positive target version")
                        },
                        |candidate| candidate.target.version,
                    ),
            },
            theta: result.theta.clone(),
            lambdas: result.lambdas,
            final_state: result.final_state.map(Into::into),
        })
        .collect();
    HierState {
        generation: HierStateGeneration::CURRENT,
        fingerprint,
        outer_iterations,
        bodies,
        realizations,
        published_bodies,
        published_realizations,
        families,
        firmware: firmware
            .iter()
            .map(|(id, offset)| (id.clone(), *offset))
            .collect(),
        sigma: contributors
            .iter()
            .zip(sigma.iter())
            .map(|(id, log)| (*id, libm::exp(*log)))
            .collect(),
        body_decrement,
        families_certified,
        joint,
        converged,
    }
}

#[derive(serde::Serialize)]
struct GaugeEndpointState<'a> {
    designated: &'a str,
    exposure_mode: u32,
    wb_mode: u32,
    anchored_delta: bool,
}

fn gauge_endpoint_state(gauge: &ComponentGauge) -> GaugeEndpointState<'_> {
    GaugeEndpointState {
        designated: gauge.designated.as_str(),
        exposure_mode: gauge.exposure_mode.0,
        wb_mode: gauge.wb_mode.0,
        anchored_delta: gauge.anchored_delta,
    }
}

#[derive(serde::Serialize)]
struct ComponentEndpointState<'a> {
    schema: &'static str,
    kind: &'static str,
    component: usize,
    sweep: usize,
    theta: &'a [f64],
    sigma_log: &'a [f64],
    contributors: &'a [ContributorId],
    families: Vec<component::FamilyEndpointState<'a>>,
    clip_joints: &'a [usize],
    dimension: usize,
    outer_count: usize,
    image_start: usize,
    gauge: GaugeEndpointState<'a>,
    cost: f64,
    iterations: usize,
    sweeps: usize,
    samples: usize,
    trust_radius: Option<f64>,
    positive_trust_radius: Option<f64>,
    gradient_reference: Option<f64>,
    evaluations: usize,
    remaining: f64,
}

#[allow(clippy::too_many_arguments)]
fn component_endpoint_state<'a>(
    problem: &'a component::ComponentProblem,
    gauge: &'a ComponentGauge,
    component: usize,
    sweep: usize,
    cost: f64,
    iterations: usize,
    sweeps: usize,
    trust_radius: Option<crate::TrustRadius>,
    positive_trust_radius: Option<crate::TrustRadius>,
    gradient_reference: Option<f64>,
    evaluations: usize,
    remaining: f64,
) -> ComponentEndpointState<'a> {
    ComponentEndpointState {
        schema: "looklab-clip-campaign-endpoint/1",
        kind: "component-last-accepted",
        component,
        sweep,
        theta: problem.theta(),
        sigma_log: problem.sigma_log(),
        contributors: problem.contributors(),
        families: problem.family_endpoint_states(),
        clip_joints: problem.clip_joints(),
        dimension: problem.dimension(),
        outer_count: problem.outer_count(),
        image_start: problem.image_start(),
        gauge: gauge_endpoint_state(gauge),
        cost,
        iterations,
        sweeps,
        samples: problem.samples(),
        trust_radius: trust_radius.map(crate::TrustRadius::get),
        positive_trust_radius: positive_trust_radius.map(crate::TrustRadius::get),
        gradient_reference,
        evaluations,
        remaining,
    }
}

#[derive(serde::Serialize)]
struct HierarchicalFamilyState<'a> {
    target: &'a FamilyTargetId,
    theta: &'a [f64],
    lambdas: StageLambdas,
    clip_k: f64,
}

#[derive(serde::Serialize)]
struct HierarchicalEndpointState<'a> {
    schema: &'static str,
    kind: &'static str,
    converged: bool,
    families_certified: bool,
    outer_iterations: usize,
    evaluations: usize,
    body_decrement: Option<f64>,
    sigma_v: &'a [(ContributorId, f64)],
    families: Vec<HierarchicalFamilyState<'a>>,
    components: Vec<GaugeEndpointState<'a>>,
    limitations: Vec<&'static str>,
    family_certificate: Option<crate::fit::endpoint::CertificateSummary>,
    body_certificate: Option<crate::fit::endpoint::CertificateSummary>,
    native_body_certificate: Option<crate::fit::endpoint::CertificateSummary>,
}

fn limitation_label(limitation: &HierLimitation) -> &'static str {
    match limitation {
        HierLimitation::NotConverged => "not-converged",
        HierLimitation::NoFamilyCertificate => "no-family-certificate",
        HierLimitation::FamilyNotStationary => "family-not-stationary",
        HierLimitation::BodyCertificateUnavailable => "body-certificate-unavailable",
        HierLimitation::BodyNotStationary => "body-not-stationary",
        HierLimitation::NativeBodyNotStationary => "native-body-not-stationary",
        HierLimitation::PolishPlateau { .. } => "polish-plateau",
        HierLimitation::PlateauAboveTolerance { .. } => "plateau-above-tolerance",
        HierLimitation::RecipeStageInfeasible => "recipe-stage-infeasible",
        HierLimitation::NominalClipForProbeUncertainty => "nominal-clip-for-probe-uncertainty",
        HierLimitation::HeldOutRefitFailed => "held-out-refit-failed",
    }
}

fn hierarchical_endpoint_state(fit: &HierarchicalFit) -> HierarchicalEndpointState<'_> {
    HierarchicalEndpointState {
        schema: "looklab-clip-campaign-endpoint/1",
        kind: "hierarchical-terminal-state",
        converged: fit.diagnostics.converged,
        families_certified: fit.state.families_certified,
        outer_iterations: fit.diagnostics.outer_iterations,
        evaluations: fit.diagnostics.evaluations,
        body_decrement: fit.diagnostics.body_decrement,
        sigma_v: &fit.diagnostics.sigma_v,
        families: fit
            .families
            .iter()
            .map(|family| HierarchicalFamilyState {
                target: &family.target,
                theta: &family.theta,
                lambdas: family.lambdas,
                clip_k: family.clip_k,
            })
            .collect(),
        components: fit.components.iter().map(gauge_endpoint_state).collect(),
        limitations: fit
            .diagnostics
            .limitations
            .iter()
            .map(limitation_label)
            .collect(),
        family_certificate: fit
            .diagnostics
            .family_certificate
            .as_ref()
            .map(crate::fit::endpoint::certificate_summary),
        body_certificate: fit
            .diagnostics
            .body_certificate
            .as_ref()
            .map(crate::fit::endpoint::certificate_summary),
        native_body_certificate: fit
            .diagnostics
            .native_body_certificate
            .as_ref()
            .map(crate::fit::endpoint::certificate_summary),
    }
}

fn hierarchical_outcome(fit: &HierarchicalFit) -> &'static str {
    if fit.diagnostics.converged {
        return "certified-stationary";
    }
    let unresolved = [
        fit.diagnostics.family_certificate,
        fit.diagnostics.body_certificate,
        fit.diagnostics.native_body_certificate,
    ]
    .into_iter()
    .flatten()
    .any(|report| {
        matches!(
            report.certificate,
            StationarityCertificate::Unresolved { .. }
        )
    });
    if unresolved {
        "unresolved"
    } else {
        "nonconverged"
    }
}

#[derive(serde::Serialize)]
struct RealizationEndpointEntry<'a> {
    id: &'a BodyRealizationId,
    target: &'a FamilyTargetId,
    clip_k: f64,
    damping: f64,
    recipe_fitted: bool,
}

#[derive(serde::Serialize)]
struct RealizationEndpointState<'a> {
    schema: &'static str,
    kind: &'static str,
    converged: bool,
    evaluations: usize,
    outer_iterations: usize,
    sigma_v: &'a [(ContributorId, f64)],
    families: Vec<&'a FamilyTargetId>,
    realizations: Vec<RealizationEndpointEntry<'a>>,
    limitations: Vec<&'static str>,
    body_certificate: Option<crate::fit::endpoint::CertificateSummary>,
    native_body_certificate: Option<crate::fit::endpoint::CertificateSummary>,
}

fn realization_endpoint_state(fit: &RealizationFit) -> RealizationEndpointState<'_> {
    RealizationEndpointState {
        schema: "looklab-clip-campaign-endpoint/1",
        kind: "realizations-terminal-state",
        converged: fit.diagnostics.converged,
        evaluations: fit.diagnostics.evaluations,
        outer_iterations: fit.diagnostics.outer_iterations,
        sigma_v: &fit.diagnostics.sigma_v,
        families: fit.families.iter().map(|family| &family.target).collect(),
        realizations: fit
            .realizations
            .iter()
            .map(|realization| RealizationEndpointEntry {
                id: &realization.id,
                target: &realization.target,
                clip_k: realization.clip_k,
                damping: realization.damping,
                recipe_fitted: realization.recipe_fitted,
            })
            .collect(),
        limitations: fit
            .diagnostics
            .limitations
            .iter()
            .map(limitation_label)
            .collect(),
        body_certificate: fit
            .diagnostics
            .body_certificate
            .as_ref()
            .map(crate::fit::endpoint::certificate_summary),
        native_body_certificate: fit
            .diagnostics
            .native_body_certificate
            .as_ref()
            .map(crate::fit::endpoint::certificate_summary),
    }
}

fn realization_outcome(fit: &RealizationFit) -> &'static str {
    if fit.diagnostics.not_fitted.is_some() {
        return "not-fitted-no-usable-capture";
    }
    if fit.diagnostics.native_not_fitted.is_some() && fit.recipe_publishable() {
        return "recipe-certified-native-not-fitted";
    }
    if fit.diagnostics.converged {
        return "certified-stationary";
    }
    if fit
        .diagnostics
        .limitations
        .iter()
        .any(|limitation| matches!(limitation, HierLimitation::PlateauAboveTolerance { .. }))
    {
        return "not-certified-plateau-above-tolerance";
    }
    let unresolved = [
        fit.diagnostics.body_certificate,
        fit.diagnostics.native_body_certificate,
    ]
    .into_iter()
    .flatten()
    .any(|report| {
        matches!(
            report.certificate,
            StationarityCertificate::Unresolved { .. }
        )
    });
    if unresolved {
        "unresolved"
    } else {
        "nonconverged"
    }
}

/// Fit every family from its native evidence, then run the recipe stage with
/// every family target frozen.
pub fn fit_hierarchical(input: &HierInput, options: &HierOptions) -> Result<HierarchicalFit> {
    let mut options = options.clone();
    bind_firmware_references(input, &mut options)?;
    run_hierarchical(input, &options, None)
}

fn run_hierarchical(
    input: &HierInput,
    options: &HierOptions,
    endpoint: Option<&NativeEndpoint>,
) -> Result<HierarchicalFit> {
    #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
    let capture = replay::CallCapture::hierarchical(input, options, endpoint)?;
    let owner = crate::fit::endpoint::open_from_env()?;
    let result = fit_hierarchical_impl(
        input,
        options,
        endpoint,
        #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
        capture.as_ref(),
    );
    let outcome = match &result {
        Ok(fit) => {
            #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
            if let Some(capture) = capture
                && let Err(error) = capture.finish(fit)
            {
                crate::fit::endpoint::finish(owner, false, "hierarchical-error")?;
                return Err(error);
            }
            let outcome = hierarchical_outcome(fit);
            if crate::fit::endpoint::enabled() {
                let state = hierarchical_endpoint_state(fit);
                if let Err(error) = crate::fit::endpoint::record_terminal_json(
                    outcome,
                    fit.diagnostics.converged.then_some("stationary"),
                    Some(fit.diagnostics.converged),
                    &state,
                ) {
                    crate::fit::endpoint::finish(owner, false, "hierarchical-error")?;
                    return Err(error);
                }
            }
            outcome
        }
        Err(_) => "hierarchical-error",
    };
    crate::fit::endpoint::finish(owner, result.is_ok(), outcome)?;
    result
}

fn fit_hierarchical_impl(
    input: &HierInput,
    options: &HierOptions,
    endpoint: Option<&NativeEndpoint>,
    #[cfg(all(feature = "replay", not(target_arch = "wasm32")))] capture: Option<
        &replay::CallCapture,
    >,
) -> Result<HierarchicalFit> {
    let NativeRun {
        post: post_joint, ..
    } = fit_native(input, options, endpoint, scoped::NativeMode::Legacy)?;
    #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
    if let Some(capture) = capture {
        capture.post_joint(input, options, &post_joint)?;
    }
    finish_hierarchical(input, options, post_joint)
}

struct NativeRun {
    post: PostJoint,
    calibration_covariance: Option<scoped::CalibrationJointCovariance>,
    probe_covariance: Vec<component::ProbeCalibrationCovariance>,
    progressed: bool,
    failure: Option<NumericalFailure>,
    no_proposal: Option<JointNoProposal>,
}

fn fit_native(
    input: &HierInput,
    options: &HierOptions,
    endpoint: Option<&NativeEndpoint>,
    mode: scoped::NativeMode<'_>,
) -> Result<NativeRun> {
    validate(input)?;
    if !options.local_firmware.is_empty() {
        return Err(FitError::Hierarchy(
            "local firmware requires pinned families and body calibration".to_string(),
        ));
    }
    if options.body_pin.fixed() && !mode.fixed() {
        return Err(FitError::Hierarchy(
            "fit_hierarchical requires free body coordinates".to_string(),
        ));
    }
    if input
        .families
        .iter()
        .any(|family| matches!(family.mode, FamilyMode::Pinned(_)))
    {
        return Err(FitError::Hierarchy(
            "fit_hierarchical requires free family modes".to_string(),
        ));
    }
    let state_indices = state_indices(&input.bodies);
    let groups = components(&input.bodies, &options.fit);
    let gauges = match mode {
        scoped::NativeMode::Family(pin) => vec![pin.gauge.clone()],
        _ => gauge_bindings(
            &input.bodies,
            &groups,
            &options.gauges,
            &options.gauge_scopes,
            &options.fit,
        )?
        .into_iter()
        .map(|binding| binding.gauge)
        .collect(),
    };
    let designated = designated_bodies(&input.bodies, &gauges);
    let contributors = contributors_of(&input.bodies);
    tracing::info!(
        bodies = input.bodies.len(),
        families = input.families.len(),
        components = groups.len(),
        endpoint = endpoint.is_some(),
        "hierarchical fit started"
    );
    if endpoint.is_none()
        && let Some(state) = &options.resume
        && !mode.resume_matches(state, input, options)
    {
        return Err(FitError::ResumeMismatch);
    }
    let mut effective_options = None;
    if matches!(mode, scoped::NativeMode::Legacy) && endpoint.is_none() {
        let mut resolved = options.clone();
        resolved.capture_gauges =
            scoped::resolved_capture_gauges(input, &gauges, &options.capture_gauges, &options.fit);
        effective_options = Some(resolved);
    }
    let options = effective_options.as_ref().unwrap_or(options);
    let mut body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
    let mut realization_states: Vec<RealizationState> = input
        .bodies
        .iter()
        .flat_map(|body| {
            body.realizations
                .iter()
                .map(|realization| RealizationState::initial(realization, options.fit.clip_prior.0))
        })
        .collect();
    let mut sigma = if mode.fixed() {
        vec![scoped::prior_log_sigma(&options.fit); contributors.len()]
    } else {
        initial_sigma(&contributors)
    };
    let mut firmware = BTreeMap::new();
    let mut family_theta: BTreeMap<LookId, Vec<f64>> = BTreeMap::new();
    let mut family_lambdas: BTreeMap<LookId, StageLambdas> = BTreeMap::new();
    let mut family_final_state: BTreeMap<LookId, FinalStageState> = BTreeMap::new();
    let mut family_results: BTreeMap<LookId, fit::LookOnlyResult> = BTreeMap::new();
    let mut deferred_probes: BTreeMap<LookId, fit::DeferredProbes> = BTreeMap::new();
    let mut look_map: BTreeMap<LookId, Look> = BTreeMap::new();
    let mut completed_outer = 0usize;
    let mut last_body_decrement = None;
    if let Some(state) = endpoint
        .map(|endpoint| &endpoint.state)
        .or(options.resume.as_ref())
    {
        completed_outer = state.outer_iterations;
        last_body_decrement = state.body_decrement;
        resume_states(
            input,
            &state_indices,
            state,
            ResumeTargets {
                body_states: &mut body_states,
                realization_states: &mut realization_states,
                sigma: &mut sigma,
                firmware: &mut firmware,
                family_theta: &mut family_theta,
                family_lambdas: &mut family_lambdas,
                family_final_state: &mut family_final_state,
            },
        );
    }
    anchor_firmware(input, options, &mut firmware);
    if let Some(endpoint) = endpoint {
        for (value, (_, variance)) in sigma.iter_mut().zip(&endpoint.state.sigma) {
            *value = libm::log(*variance);
        }
        last_body_decrement = None;
    }
    if mode.fixed() {
        apply_body_pin(input, options, &mut body_states)?;
        for (id, value) in contributors.iter().zip(&mut sigma) {
            if let Some(pinned) = options.pinned_sigma.get(id) {
                *value = *pinned;
            }
        }
    }
    let mut evaluations = 0usize;
    let mut remaining = options.fit.sweep_budget;
    if let Some(endpoint) = endpoint {
        for family in &input.families {
            let family_id = &family.target.family;
            if look_map.contains_key(family_id) {
                continue;
            }
            let _family = tracing::info_span!("family", family = family_id.as_str()).entered();
            let designated_body = family_designated(&input.bodies, &groups, &gauges, family_id);
            let pool = family_pool(
                family_id,
                None,
                &input.bodies,
                &state_indices,
                &body_states,
                &realization_states,
                false,
                false,
                designated_body.as_deref(),
                &firmware,
                &options.fit,
            );
            if pool.images.is_empty() {
                return Err(FitError::NoImages);
            }
            let theta = family_theta.get(family_id).map(Vec::as_slice);
            let nuisances = pool_nuisances(&pool, &realization_states);
            let lambdas = family_lambdas.get(family_id).copied();
            let scales = sigma_pairs(&contributors, &sigma);
            let problem = Problem::new_with_rows(&pool.images, &pool.rows, &options.fit)?;
            let saved = theta.ok_or(FitError::ResumeMismatch)?;
            if saved.len() < problem.layout.residual.end {
                return Err(FitError::ResumeMismatch);
            }
            let mut pooled = vec![0.0; problem.layout.total];
            pooled[..problem.layout.residual.end]
                .copy_from_slice(&saved[..problem.layout.residual.end]);
            let params = fit::seed_look_only_params(
                &problem,
                &options.fit,
                None,
                pool.nominal_clip.unwrap_or(0.03),
                &pool.rows,
                Some(&pooled),
                Some(&nuisances),
                &scales,
            )?;
            let look = params.look();
            if mode.fixed() {
                problem.report_lightness(&params, &look)?;
            }
            let clip = endpoint
                .family_clips
                .iter()
                .find(|clip| clip.target == family.target)
                .ok_or(FitError::ResumeMismatch)?
                .clip;
            let density = crate::density::build(&problem, &params, options.fit.density_floor);
            let theta = params.theta;
            family_results.insert(
                family_id.clone(),
                fit::LookOnlyResult {
                    look: look.clone(),
                    probes: ProbeUncertainty {
                        exposure_origin_sd: None,
                        probes: Vec::new(),
                        ids: Vec::new(),
                        supported_fraction: 0.0,
                    },
                    density,
                    clip_k: clip.k,
                    evaluations: 0,
                    theta: theta.clone(),
                    lambdas: lambdas.ok_or(FitError::ResumeMismatch)?,
                    final_state: None,
                    certificate: None,
                },
            );
            look_map.insert(family_id.clone(), look);
            family_theta.insert(family_id.clone(), theta);
        }
    } else {
        let stage = FamilyStage {
            input,
            state_indices: &state_indices,
            groups: &groups,
            gauges: &gauges,
            body_states: &body_states,
            realization_states: &realization_states,
            firmware: &firmware,
            contributors: &contributors,
            sigma: &sigma,
            options,
        };
        let warm = has_warm_start(input, options);
        let solves = concurrency::try_map_budgeted(
            options.threads,
            &mut remaining,
            &input.families,
            |family, remaining| {
                let family_id = &family.target.family;
                let _family = tracing::info_span!("family", family = family_id.as_str()).entered();
                stage
                    .solve_look(
                        family,
                        None,
                        family_theta.get(family_id).map(Vec::as_slice),
                        family_lambdas.get(family_id).copied(),
                        family_final_state.get(family_id).copied(),
                        remaining,
                    )
                    .map_err(|error| match error {
                        FitError::EntryOutOfDomain if warm => FitError::WarmStartOutOfDomain(
                            WarmStartBlock::Family(family_id.clone()),
                        ),
                        error => error,
                    })?
                    .ok_or(FitError::NoImages)
            },
        )?;
        for (family, solve) in input.families.iter().zip(solves) {
            let family_id = &family.target.family;
            let FamilySolve {
                result,
                layout,
                origins,
                deferred,
            } = solve;
            evaluations += result.evaluations;
            apply_family_theta(&result.theta, &layout, &origins, &mut realization_states);
            if let Some(state) = result.final_state {
                family_final_state.insert(family_id.clone(), state);
            } else {
                family_final_state.remove(family_id);
            }
            look_map.insert(family_id.clone(), result.look.clone());
            family_theta.insert(family_id.clone(), result.theta.clone());
            family_lambdas.insert(family_id.clone(), result.lambdas);
            family_results.insert(family_id.clone(), result);
            if !matches!(mode, scoped::NativeMode::Calibration)
                && let Some(inputs) = deferred
            {
                deferred_probes.insert(family_id.clone(), inputs);
            }
        }
    }

    let mut outer_iterations = completed_outer;
    let mut exhausted = false;
    let mut progressed = false;
    let mut failure = None;
    let mut no_proposal = None;
    let mut last_change = f64::INFINITY;
    let mut last_body_plateau = false;
    let invocation_end = completed_outer + options.outer_iterations.max(1);
    if endpoint.is_none() {
        for iteration in completed_outer..invocation_end {
            outer_iterations = iteration + 1;
            let _outer = tracing::info_span!("outer", iteration).entered();
            tracing::info!("outer iteration started");
            failure = None;
            if !mode.fixed() {
                let trial = TrialContext {
                    input,
                    state_indices: &state_indices,
                    realization_states: &realization_states,
                    groups: &groups,
                    gauges: &gauges,
                    firmware: &firmware,
                    look_map: &look_map,
                    contributors: &contributors,
                    sigma: &sigma,
                    stage: FitStage::Native,
                    options,
                };
                let mut work = TrialWork {
                    remaining: &mut remaining,
                    evaluations: &mut evaluations,
                };
                trial.apply_pins(&mut body_states, &mut work)?;
            }
            let previous_bodies = body_states.clone();
            let previous_realizations = realization_states.clone();
            let mut all_pairs: Vec<Vec<SigmaSample>> = vec![Vec::new(); contributors.len()];
            let mut body_decrement: Option<f64> = Some(0.0);
            let mut body_plateau = true;
            let response_lambdas = if mode.fixed() {
                input
                    .families
                    .iter()
                    .filter_map(|family| {
                        family_lambdas
                            .get(&family.target.family)
                            .map(|lambda| (family.target.clone(), *lambda))
                    })
                    .collect()
            } else {
                BTreeMap::new()
            };
            for (component, members) in groups.iter().enumerate() {
                if crate::fit::fit_diag() {
                    eprintln!(
                        "hier component {component} bodies {} recipe false",
                        members.len()
                    );
                }
                let gauge = &gauges[component];
                for index in members {
                    let delta_gauge = if mode.fixed() {
                        None
                    } else {
                        delta_gauge_term(&input.bodies, members, *index, &body_states, gauge)
                    };
                    let outcome = fit_body(
                        &input.bodies[*index],
                        &state_indices[*index],
                        &mut realization_states,
                        &mut body_states[*index],
                        &look_map,
                        &firmware,
                        gauge,
                        designated[*index],
                        !options.body_pin.fixed(),
                        &sigma,
                        &contributors,
                        options,
                        false,
                        if mode.fixed() {
                            BodyHandoff::Preserve
                        } else {
                            BodyHandoff::Project
                        },
                        &mut remaining,
                        delta_gauge.as_ref(),
                        &response_lambdas,
                    )?;
                    tracing::info!(
                        component,
                        body = input.bodies[*index].id.as_str(),
                        status = ?outcome.status,
                        plateau = outcome.plateau,
                        evaluations = outcome.evaluations,
                        "body block fitted"
                    );
                    for (slot, list) in all_pairs.iter_mut().enumerate() {
                        list.extend(outcome.pairs[slot].iter().copied());
                    }
                    evaluations += outcome.evaluations;
                    progressed |= outcome.progressed;
                    body_plateau &= outcome.plateau;
                    if outcome.status == BodyStatus::Infeasible {
                        return Err(FitError::BodyInverseDomain);
                    }
                    if remaining <= 0.0 {
                        failure = Some(NumericalFailure {
                            block: NumericalBlock::Body(input.bodies[*index].id.clone()),
                            report: unresolved_native_report(CertificateTermination::WorkLimit),
                            no_proposal: None,
                        });
                    }
                    if outcome.status == BodyStatus::WorkLimit {
                        exhausted = true;
                        failure = Some(NumericalFailure {
                            block: NumericalBlock::Body(input.bodies[*index].id.clone()),
                            report: unresolved_native_report(CertificateTermination::WorkLimit),
                            no_proposal: None,
                        });
                        break;
                    }
                    body_decrement = match (body_decrement, outcome.decrement) {
                        (Some(current), Some(value)) => Some(current.max(value)),
                        _ => None,
                    };
                }
                if exhausted {
                    break;
                }
            }
            if exhausted {
                tracing::info!(stop = "work-limit", "outer iteration finished");
                break;
            }
            let previous_sigma = sigma.clone();
            update_sigma(&mut sigma, &all_pairs, &options.fit);
            last_body_decrement = body_decrement;
            if remaining <= 0.0 {
                exhausted = true;
                tracing::info!(stop = "work-limit", "outer iteration finished");
                break;
            }

            let mut change = body_states
                .iter()
                .zip(previous_bodies.iter())
                .map(|(current, previous)| body_distance(current, previous))
                .fold(0.0_f64, f64::max);
            change = change.max(
                realization_states
                    .iter()
                    .zip(previous_realizations.iter())
                    .map(|(current, previous)| realization_distance(current, previous))
                    .fold(0.0_f64, f64::max),
            );
            change = change.max(
                sigma
                    .iter()
                    .zip(previous_sigma.iter())
                    .map(|(current, previous)| (current - previous).abs())
                    .fold(0.0_f64, f64::max),
            );
            // Move every non-Look parameter first: the body step, sigma, firmware and gauge
            // recentre all precede the Look solves, so the last move before certification is
            // a Look solve.
            let estimates = {
                let stage = FamilyStage {
                    input,
                    state_indices: &state_indices,
                    groups: &groups,
                    gauges: &gauges,
                    body_states: &body_states,
                    realization_states: &realization_states,
                    firmware: &firmware,
                    contributors: &contributors,
                    sigma: &sigma,
                    options,
                };
                concurrency::try_map_budgeted(
                    options.threads,
                    &mut remaining,
                    &input.families,
                    |family, remaining| match look_map.get(&family.target.family) {
                        Some(look) => {
                            stage.estimate_firmware(&family.target.family, look, remaining)
                        }
                        None => Ok(FirmwareEstimate::default()),
                    },
                )?
            };
            for estimate in estimates {
                evaluations += estimate.evaluations;
                firmware.extend(estimate.accepted);
            }
            let solves = {
                let stage = FamilyStage {
                    input,
                    state_indices: &state_indices,
                    groups: &groups,
                    gauges: &gauges,
                    body_states: &body_states,
                    realization_states: &realization_states,
                    firmware: &firmware,
                    contributors: &contributors,
                    sigma: &sigma,
                    options,
                };
                concurrency::try_map_budgeted(
                    options.threads,
                    &mut remaining,
                    &input.families,
                    |family, remaining| {
                        let family_id = &family.target.family;
                        let _family =
                            tracing::info_span!("family", family = family_id.as_str()).entered();
                        stage.solve_look(
                            family,
                            look_map.get(family_id),
                            family_theta.get(family_id).map(Vec::as_slice),
                            family_lambdas.get(family_id).copied(),
                            family_final_state.get(family_id).copied(),
                            remaining,
                        )
                    },
                )?
            };
            for (family, solve) in input.families.iter().zip(solves) {
                let Some(FamilySolve {
                    result,
                    layout,
                    origins,
                    deferred,
                }) = solve
                else {
                    continue;
                };
                let family_id = &family.target.family;
                evaluations += result.evaluations;
                if let Some(report) = result.certificate
                    && !report.certificate.is_certified_stationary()
                {
                    failure = Some(NumericalFailure {
                        block: NumericalBlock::Family(family_id.clone()),
                        report,
                        no_proposal: None,
                    });
                }
                apply_family_theta(&result.theta, &layout, &origins, &mut realization_states);
                if let Some(state) = result.final_state {
                    family_final_state.insert(family_id.clone(), state);
                } else {
                    family_final_state.remove(family_id);
                }
                if let Some(previous) = look_map.get(family_id) {
                    change = change.max(look_distance(previous, &result.look));
                }
                family_theta.insert(family_id.clone(), result.theta.clone());
                family_lambdas.insert(family_id.clone(), result.lambdas);
                look_map.insert(family_id.clone(), result.look.clone());
                family_results.insert(family_id.clone(), result);
                if !matches!(mode, scoped::NativeMode::Calibration)
                    && let Some(inputs) = deferred
                {
                    deferred_probes.insert(family_id.clone(), inputs);
                }
            }
            if remaining <= 0.0 {
                exhausted = true;
            }
            last_change = change;
            last_body_plateau = body_plateau;
            tracing::info!(change, body_plateau, exhausted, "outer iteration finished");
            if change < 1e-5 && body_plateau && !exhausted {
                break;
            }
            if exhausted {
                break;
            }
        }

        if !mode.fixed() {
            let trial = TrialContext {
                input,
                state_indices: &state_indices,
                realization_states: &realization_states,
                groups: &groups,
                gauges: &gauges,
                firmware: &firmware,
                look_map: &look_map,
                contributors: &contributors,
                sigma: &sigma,
                stage: FitStage::Native,
                options,
            };
            let mut work = TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            };
            trial.apply_pins(&mut body_states, &mut work)?;
        }
    }
    let mut joint_reports = Vec::new();
    let mut calibration_covariance = None;
    let mut probe_covariance = Vec::new();
    let mut joint_probe_moments = BTreeMap::new();
    let mut joint_response_covariances = BTreeMap::new();
    let mut probe_covariance_absences = BTreeMap::new();
    let mut capture_records = Vec::new();
    let mut estimated_noise = BTreeSet::new();
    let mut joint_converged = true;
    let mut joint_states = vec![FinalStageState::default(); groups.len()];
    for (component, members) in groups.iter().enumerate() {
        let _component = tracing::info_span!("component", component).entered();
        let gauge = &gauges[component];
        let Some(mut problem) = component::ComponentProblem::build(
            input,
            members,
            &state_indices,
            &body_states,
            &realization_states,
            &family_theta,
            &family_lambdas,
            &firmware,
            gauge,
            &designated,
            &sigma,
            &contributors,
            options,
            match endpoint {
                Some(endpoint) if !endpoint.residual_masks.is_empty() => {
                    component::ResidualFrame::Captured(&endpoint.residual_masks)
                }
                _ if mode.strict() && !options.fit.fit_residual => {
                    component::ResidualFrame::Disabled
                }
                _ => component::ResidualFrame::InputSupport,
            },
        ) else {
            tracing::info!(bodies = members.len(), "joint refinement unavailable");
            joint_converged = false;
            if !exhausted {
                failure = Some(NumericalFailure {
                    block: NumericalBlock::Joint,
                    report: unresolved_native_report(CertificateTermination::InvalidObjective),
                    no_proposal: None,
                });
            }
            continue;
        };
        if endpoint.is_some() && !problem.preserves_family_coordinates(&family_theta) {
            return Err(FitError::Hierarchy(
                "native endpoint component layout changes saved Look coordinates".to_string(),
            ));
        }
        if let Some(endpoint) = endpoint
            && !endpoint.residual_masks.is_empty()
        {
            for family in problem.family_endpoint_states() {
                let mask = endpoint
                    .residual_masks
                    .iter()
                    .find(|mask| &mask.target.family == family.id)
                    .ok_or(FitError::ResumeMismatch)?;
                if mask.residual_free.as_slice() != family.residual_free {
                    return Err(FitError::Hierarchy(
                        "native endpoint residual coordinate mask changed".to_string(),
                    ));
                }
            }
        }
        let resumed = options
            .resume
            .as_ref()
            .and_then(|state| state.joint.get(component))
            .copied()
            .unwrap_or_default();
        let mut radius = resumed.trust_radius;
        let mut positive_radius = resumed.positive_trust_radius;
        let mut radius_memory = fit::StepMemory::default();
        let mut gradient_scale = resumed.gradient_reference;
        let mut cert_warm = None;
        let mut recent: Vec<f64> = Vec::new();
        let mut certified = false;
        let mut covariance = None;
        let mut joint_sweeps = 0usize;
        let mut component_no_proposal = None;
        let mut linear = match problem.linearize() {
            Ok(linear) => linear,
            Err(_) => {
                tracing::info!(bodies = members.len(), "joint linearization failed");
                joint_converged = false;
                if !exhausted {
                    failure = Some(NumericalFailure {
                        block: NumericalBlock::Joint,
                        report: unresolved_native_report(CertificateTermination::InvalidObjective),
                        no_proposal: None,
                    });
                }
                continue;
            }
        };
        estimated_noise.extend(profiled_ids(&contributors, &linear.pairs));
        tracing::info!(
            bodies = members.len(),
            dimension = linear.model.dim,
            cost = linear.cost,
            "joint refinement started"
        );
        let mut bind_joint_moments = |problem: &component::ComponentProblem,
                                      linear: &component::ComponentLinearization,
                                      certified: bool|
         -> Result<()> {
            if matches!(mode, scoped::NativeMode::Calibration) {
                return Ok(());
            }
            let absence = if endpoint.is_some() {
                Some(ProbeCovarianceAbsence::HistoricalCertification)
            } else if problem.family_ids().len() > 1 {
                Some(ProbeCovarianceAbsence::MultiFamilyComponent)
            } else if !certified {
                Some(ProbeCovarianceAbsence::UncertifiedEndpoint)
            } else {
                None
            };
            if let Some(reason) = absence {
                probe_covariance_absences
                    .extend(problem.family_ids().map(|id| (id.clone(), reason)));
                return Ok(());
            }
            let inverse = problem.uncertainty_inverse(linear)?;
            joint_response_covariances.extend(problem.response_covariances(linear, &inverse)?);
            joint_probe_moments.extend(problem.probe_moments(
                linear,
                &inverse,
                &designated,
                endpoint.is_some(),
            )?);
            if let scoped::NativeMode::Family(pin) = mode {
                probe_covariance = problem.calibration_probe_covariance(
                    &inverse,
                    input,
                    pin.joint_covariance.as_ref(),
                )?;
            }
            Ok(())
        };
        if endpoint.is_some() {
            let mut next_sigma = sigma.clone();
            update_sigma(&mut next_sigma, &linear.pairs, &options.fit);
            let moved = next_sigma
                .iter()
                .zip(&sigma)
                .map(|(current, previous)| (current - previous).abs())
                .fold(0.0_f64, f64::max);
            if moved > 1e-6 {
                joint_converged = false;
            }
            let solve = fit::JointSolve::new(&linear.model, 0.0).map_err(|_| {
                FitError::Hierarchy("native endpoint joint factorization failed".to_string())
            })?;
            let report = fit::certified_bound(
                &linear.model,
                &solve,
                &mut cert_warm,
                CertificateOrigin::PostFitRecertification,
            );
            tracing::info!(
                certificate = ?report.certificate,
                sigma_moved = moved,
                "endpoint component certificate"
            );
            joint_converged &= report.certificate.is_certified_stationary();
            bind_joint_moments(
                &problem,
                &linear,
                report.certificate.is_certified_stationary(),
            )?;
            joint_reports.push(report);
            continue;
        }
        let mut sweeps = 0..options.fit.max_sweeps;
        let final_linear = loop {
            let Some(sweep) = sweeps.next() else {
                break Some(linear);
            };
            joint_sweeps += 1;
            let mut next_sigma = sigma.clone();
            update_sigma(&mut next_sigma, &linear.pairs, &options.fit);
            let moved = next_sigma
                .iter()
                .zip(&sigma)
                .map(|(current, previous)| (current - previous).abs())
                .fold(0.0_f64, f64::max);
            let mut noise_settled = true;
            if moved > 1e-6 {
                sigma = next_sigma;
                problem.set_sigma(&sigma);
                // Release the previous linearization before building its
                // replacement so two full component models are never live.
                drop(linear);
                linear = match problem.linearize() {
                    Ok(linear) => linear,
                    Err(_) => {
                        joint_converged = false;
                        break None;
                    }
                };
                if mode.strict() {
                    let mut profiled = sigma.clone();
                    update_sigma(&mut profiled, &linear.pairs, &options.fit);
                    noise_settled = profiled
                        .iter()
                        .zip(&sigma)
                        .all(|(current, previous)| (current - previous).abs() <= 1e-6);
                }
            }
            if noise_settled {
                recent.push(linear.cost);
                if recent.len() > 5 {
                    recent.remove(0);
                }
            }
            let plateau = noise_settled
                && recent.len() >= 5
                && (recent[0] - recent[recent.len() - 1]).abs() <= 1e-3 * recent[0].abs().max(1.0);
            // One factorization per linearization serves the plateau certificate,
            // the trust-region preconditioner and the convergence certificate.
            let solve = fit::JointSolve::new(&linear.model, 0.0).ok();
            if plateau && let Some(solve) = &solve {
                let report = fit::certified_bound(
                    &linear.model,
                    solve,
                    &mut cert_warm,
                    CertificateOrigin::FinalStage,
                );
                tracing::info!(sweep, certificate = ?report.certificate, "joint plateau certificate");
                if report.certificate.is_certified_stationary() {
                    if matches!(mode, scoped::NativeMode::Calibration) {
                        covariance = Some(problem.calibration_joint_covariance(
                            &linear.model,
                            solve,
                            input,
                        )?);
                    }
                    if mode.strict() {
                        capture_records.extend(problem.capture_covariance(
                            &linear.model,
                            solve,
                            covariance.as_ref(),
                        )?);
                    }
                    joint_reports.push(report);
                    certified = true;
                    break Some(linear);
                }
            }
            let theta = problem.theta().to_vec();
            let cost = linear.cost;
            let before_evaluations = evaluations;
            // The attempt's closures and pass scratch borrow the current
            // linearization. Keep them in an inner scope so they are released
            // before any replacement linearization is built.
            let outcome = {
                let mut raw_direction = vec![0.0_f64; linear.raw_len];
                let mut raw_out = vec![0.0_f64; linear.raw_len];
                let mut scratch = crate::predict::CurvatureScratch::default();
                let mut evaluate = |candidate: &[f64]| {
                    Some(
                        problem
                            .objective(candidate)
                            .map_or((f64::INFINITY, false), |cost| (cost, true)),
                    )
                };
                let mut full = |direction: &[f64], out: &mut [f64]| {
                    linear.apply(
                        direction,
                        out,
                        &mut raw_direction,
                        &mut raw_out,
                        &mut scratch,
                    )
                };
                fit::component_attempts(
                    &linear.model,
                    &theta,
                    problem.joint_bounds(),
                    component,
                    sweep,
                    cost,
                    &mut radius,
                    &mut positive_radius,
                    &mut radius_memory,
                    &mut gradient_scale,
                    &mut cert_warm,
                    &mut evaluations,
                    &mut remaining,
                    problem.samples(),
                    options.fit.sweep_budget,
                    solve.as_ref(),
                    &mut evaluate,
                    &mut full,
                )
            };
            let (label, step, iterations) = match &outcome {
                fit::ComponentStepOutcome::Accepted {
                    step, iterations, ..
                } => ("Accepted", *step, *iterations),
                fit::ComponentStepOutcome::Stationary(_) => ("Stationary", "-", 0),
                fit::ComponentStepOutcome::Stalled(_) => ("Stalled", "-", 0),
                fit::ComponentStepOutcome::Budget => ("Budget", "-", 0),
                fit::ComponentStepOutcome::Endpoint(_) => ("Endpoint", "-", 0),
            };
            let terminal_no_proposal =
                outcome.no_proposal(component, sweep, evaluations - before_evaluations);
            tracing::info!(
                sweep,
                cost,
                outcome = label,
                step,
                iterations,
                dimension = linear.model.dim,
                "joint sweep"
            );
            if crate::fit::fit_diag() {
                eprintln!(
                    "hier joint component {component} sweep {sweep} outcome {label} step {step} iterations {iterations} evaluations {} rows {} remaining {remaining:.3e}",
                    evaluations - before_evaluations,
                    linear.model.row_count()
                );
                if let Some(stats) = linear.derivative_stats() {
                    eprintln!(
                        "hier joint derivatives cache_budget={} cache_bytes={} cached_rows={} native_rows={} assembly_curvature_rows={} cached_row_visits={} regenerated_linear_rows={} regenerated_curvature_rows={} failed_visits={}",
                        stats.cache_budget,
                        stats.cache_bytes,
                        stats.cached_rows,
                        stats.native_rows,
                        stats.assembly_curvature_rows,
                        stats.cached_row_visits,
                        stats.regenerated_linear_rows,
                        stats.regenerated_curvature_rows,
                        stats.failed_visits,
                    );
                }
            }
            match outcome {
                fit::ComponentStepOutcome::Accepted {
                    theta, iterations, ..
                } => {
                    problem.set_theta(theta);
                    if !mode.strict() {
                        let mut next_sigma = sigma.clone();
                        update_sigma(&mut next_sigma, &linear.pairs, &options.fit);
                        sigma = next_sigma;
                        problem.set_sigma(&sigma);
                    }
                    // The accepted step is fully captured in `theta` and the
                    // sigma update above. Release the consumed linearization
                    // before rebuilding at the accepted state so the old and
                    // replacement component models are never live together.
                    drop(linear);
                    linear = match problem.linearize() {
                        Ok(linear) => linear,
                        Err(_) => {
                            joint_converged = false;
                            break None;
                        }
                    };
                    progressed |= mode.strict() && cost_improved(cost, linear.cost);
                    if crate::fit::endpoint::enabled() {
                        let state = component_endpoint_state(
                            &problem,
                            gauge,
                            component,
                            sweep,
                            linear.cost,
                            iterations,
                            joint_sweeps,
                            radius,
                            positive_radius,
                            gradient_scale,
                            evaluations,
                            remaining,
                        );
                        crate::fit::endpoint::record_component(component, &state)?;
                    }
                }
                fit::ComponentStepOutcome::Stationary(_) if mode.strict() => {}
                fit::ComponentStepOutcome::Stationary(report) => {
                    joint_reports.push(report);
                    certified = true;
                    break Some(linear);
                }
                fit::ComponentStepOutcome::Stalled(_) | fit::ComponentStepOutcome::Budget => {
                    if let Some(diagnostic) = terminal_no_proposal {
                        tracing::info!(
                            component,
                            sweep,
                            reason = ?diagnostic.reason,
                            "joint stalled without proposal"
                        );
                        component_no_proposal = Some(diagnostic);
                        no_proposal = Some(diagnostic);
                    }
                    joint_converged = false;
                    break Some(linear);
                }
                fit::ComponentStepOutcome::Endpoint(error) => return Err(error),
            }
        };
        if !certified && !exhausted && !progressed && mode.strict() {
            let report = match &final_linear {
                Some(linear) => match fit::JointSolve::new(&linear.model, 0.0) {
                    Ok(solve) => fit::certified_bound(
                        &linear.model,
                        &solve,
                        &mut cert_warm,
                        CertificateOrigin::FinalStage,
                    ),
                    Err(_) => unresolved_native_report(CertificateTermination::Factorization),
                },
                None => unresolved_native_report(CertificateTermination::InvalidObjective),
            };
            tracing::info!(certificate = ?report.certificate, bounds = ?report.bounds, "uncertified joint component");
            failure = Some(NumericalFailure {
                block: NumericalBlock::Joint,
                report,
                no_proposal: component_no_proposal,
            });
        }
        if (certified || !mode.strict())
            && let Some(linear) = final_linear
        {
            bind_joint_moments(&problem, &linear, certified)?;
        }
        tracing::info!(
            sweeps = joint_sweeps,
            certified,
            certificate = ?joint_reports
                .last()
                .filter(|_| certified)
                .map(|report| report.certificate),
            "joint refinement finished"
        );
        if crate::fit::fit_diag() {
            eprintln!(
                "hier joint component {component} sweeps {joint_sweeps} certified {certified}"
            );
        }
        if !certified {
            joint_converged = false;
        }
        if let Some(covariance) = covariance {
            calibration_covariance = Some(covariance);
        }
        joint_states[component] = FinalStageState {
            trust_radius: radius,
            positive_trust_radius: positive_radius,
            gradient_reference: gradient_scale,
        };
        problem.write_back(
            &mut body_states,
            &mut realization_states,
            &mut family_theta,
            &mut firmware,
            &mut look_map,
        );
        for family in &input.families {
            let family_id = &family.target.family;
            let (Some(look), Some(theta)) = (look_map.get(family_id), family_theta.get(family_id))
            else {
                continue;
            };
            if let Some(result) = family_results.get_mut(family_id) {
                result.look = look.clone();
                result.theta = theta.clone();
                result.final_state = None;
                if endpoint.is_none()
                    && let Some(clip) = problem.nominal_clip(family_id, &designated)
                {
                    result.clip_k = clip;
                }
            }
        }
    }
    for (slot, covariance) in joint_response_covariances {
        realization_states[slot].response_covariance = Some(covariance);
    }
    let post_joint = PostJoint {
        state_indices,
        groups,
        gauges,
        designated,
        contributors,
        body_states,
        realization_states,
        captures: capture_records,
        sigma,
        estimated_noise,
        firmware,
        family_theta,
        family_lambdas,
        family_final_state,
        family_results,
        deferred_probes,
        joint_probe_moments,
        probe_covariance_absences,
        look_map,
        completed_outer,
        last_body_decrement,
        evaluations,
        remaining,
        outer_iterations,
        exhausted,
        last_change,
        last_body_plateau,
        joint_reports,
        joint_converged,
        joint_states,
        fixed_endpoint: endpoint.is_some(),
    };
    Ok(NativeRun {
        post: post_joint,
        calibration_covariance,
        probe_covariance,
        progressed,
        failure,
        no_proposal,
    })
}

fn unresolved_native_report(termination: CertificateTermination) -> StationarityReport {
    StationarityReport {
        origin: CertificateOrigin::FinalStage,
        certificate: StationarityCertificate::Unresolved { termination },
        work: None,
        bounds: None,
    }
}

#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
struct PostJoint {
    state_indices: Vec<Vec<usize>>,
    groups: Vec<Vec<usize>>,
    gauges: Vec<ComponentGauge>,
    designated: Vec<bool>,
    contributors: Vec<ContributorId>,
    body_states: Vec<BodyState>,
    realization_states: Vec<RealizationState>,
    captures: Vec<crate::CaptureNuisance>,
    sigma: Vec<f64>,
    #[cfg_attr(feature = "replay", serde(default))]
    estimated_noise: BTreeSet<ContributorId>,
    firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    family_theta: BTreeMap<LookId, Vec<f64>>,
    family_lambdas: BTreeMap<LookId, StageLambdas>,
    family_final_state: BTreeMap<LookId, FinalStageState>,
    family_results: BTreeMap<LookId, fit::LookOnlyResult>,
    deferred_probes: BTreeMap<LookId, fit::DeferredProbes>,
    joint_probe_moments: BTreeMap<LookId, Vec<crate::uncertainty::JointProbeMoment>>,
    #[cfg_attr(feature = "replay", serde(default))]
    probe_covariance_absences: BTreeMap<LookId, ProbeCovarianceAbsence>,
    look_map: BTreeMap<LookId, Look>,
    completed_outer: usize,
    last_body_decrement: Option<f64>,
    evaluations: usize,
    remaining: f64,
    outer_iterations: usize,
    exhausted: bool,
    last_change: f64,
    last_body_plateau: bool,
    joint_reports: Vec<StationarityReport>,
    joint_converged: bool,
    joint_states: Vec<FinalStageState>,
    fixed_endpoint: bool,
}

fn finish_hierarchical(
    input: &HierInput,
    options: &HierOptions,
    post_joint: PostJoint,
) -> Result<HierarchicalFit> {
    let (start, publication_error) = prepare_hierarchical(input, options, post_joint);
    let memoizable = !start.fixed_endpoint && options.resume.is_none();
    let mut fit = finish_recipe(input, options, &start, publication_error)?;
    if memoizable {
        let digest = native_stage::digest_with_gauges(input, options, Ok(&start.gauges));
        fit.native_stage = Some(NativeStageMemo::new(digest, start));
    }
    Ok(fit)
}

fn prepare_hierarchical(
    input: &HierInput,
    options: &HierOptions,
    post_joint: PostJoint,
) -> (RecipeStart, Option<FitError>) {
    let PostJoint {
        state_indices,
        groups,
        gauges,
        designated,
        contributors,
        body_states,
        realization_states,
        captures,
        sigma,
        estimated_noise,
        firmware,
        family_theta,
        family_lambdas,
        family_final_state,
        family_results,
        mut deferred_probes,
        joint_probe_moments,
        probe_covariance_absences,
        look_map,
        completed_outer,
        last_body_decrement,
        mut evaluations,
        remaining,
        outer_iterations,
        exhausted,
        last_change,
        last_body_plateau,
        joint_reports,
        joint_converged,
        joint_states,
        fixed_endpoint,
    } = post_joint;
    let joint_certificate = if joint_reports.is_empty() {
        None
    } else {
        Some(combine_body_certificates(joint_reports))
    };
    if !fixed_endpoint && crate::fit::fit_diag() && std::env::var_os("LOOKLAB_HIER_SHIFT").is_some()
    {
        diag_exposure_shift(
            input,
            &state_indices,
            &body_states,
            &realization_states,
            &look_map,
            &firmware,
            &groups,
            &gauges,
            &designated,
            &sigma,
            &contributors,
            options,
            &family_theta,
            &family_lambdas,
            &family_final_state,
        );
    }
    let mut publications = BTreeMap::new();
    let mut probes_bound = true;
    let mut held_out_refit_failed = false;
    let stage = FamilyStage {
        input,
        state_indices: &state_indices,
        groups: &groups,
        gauges: &gauges,
        body_states: &body_states,
        realization_states: &realization_states,
        firmware: &firmware,
        contributors: &contributors,
        sigma: &sigma,
        options,
    };
    for family in &input.families {
        let family_id = &family.target.family;
        let binding = {
            let _family = tracing::info_span!("family", family = family_id.as_str()).entered();
            match (
                family_results.get(family_id),
                joint_probe_moments.get(family_id),
            ) {
                (Some(result), Some(moments)) => stage.bind_probes(
                    family,
                    result,
                    family_theta.get(family_id).map(Vec::as_slice),
                    fixed_endpoint,
                    family_lambdas.get(family_id).copied(),
                    moments,
                ),
                _ => Ok(None),
            }
        };
        match binding {
            Ok(None) => {}
            Err(_) => probes_bound = false,
            Ok(Some(ProbeBinding {
                probes,
                density,
                output_space,
                held_out,
                holdout_measurements,
            })) => {
                evaluations += 1;
                let held_out = held_out.unwrap_or_else(|_| {
                    probes_bound = false;
                    HeldOutEvidence::Unavailable
                });
                held_out_refit_failed |= held_out == HeldOutEvidence::RefitNotConverged;
                publications.insert(
                    family_id.clone(),
                    FamilyPublication {
                        probes,
                        probe_covariance_absence: None,
                        density,
                        output_space,
                        held_out,
                        holdout_measurements,
                    },
                );
            }
        }
    }

    let mut publication_error = None;
    let mut native_families = BTreeMap::new();
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(result) = family_results.get(family_id) else {
            continue;
        };
        if publications.contains_key(family_id) {
            continue;
        }
        let absence = probe_covariance_absences
            .get(family_id)
            .copied()
            .or(if fixed_endpoint {
                Some(ProbeCovarianceAbsence::HistoricalCertification)
            } else if !joint_converged {
                Some(ProbeCovarianceAbsence::UncertifiedEndpoint)
            } else {
                None
            });
        let mut probes = if absence.is_some() {
            ProbeUncertainty {
                exposure_origin_sd: None,
                probes: Vec::new(),
                ids: Vec::new(),
                supported_fraction: 0.0,
            }
        } else {
            match deferred_probes.remove(family_id) {
                Some(inputs) => match inputs.compute(
                    family.previous_support.as_ref(),
                    &options.fit,
                    Some(looklab_model::output::REFERENCE_OUTPUT_PIN),
                ) {
                    Ok(probes) => probes,
                    Err(error) => {
                        publication_error = Some(error);
                        break;
                    }
                },
                None => result.probes.clone(),
            }
        };
        clear_published_support(&mut probes);
        publications.insert(
            family_id.clone(),
            FamilyPublication {
                probes,
                probe_covariance_absence: absence,
                density: result.density.clone(),
                output_space: looklab_model::output::REFERENCE_OUTPUT_PIN.space(),
                held_out: HeldOutEvidence::Unavailable,
                holdout_measurements: HoldoutMeasurements::default(),
            },
        );
    }
    drop(deferred_probes);
    for (id, result) in family_results {
        native_families.insert(
            id,
            NativeFamily {
                theta: result.theta,
                lambdas: result.lambdas,
                final_state: result.final_state.map(Into::into),
                clip_k: result.clip_k,
            },
        );
    }
    let memoizable = !fixed_endpoint && options.resume.is_none();
    let (realization_states, sigma) = native_stage::pack_rows(
        input,
        realization_states,
        contributors,
        sigma,
        memoizable,
        &options.fit,
    );
    let start = RecipeStart {
        state_indices,
        groups,
        gauges,
        designated,
        body_states,
        realization_states,
        captures,
        sigma,
        estimated_noise,
        firmware,
        native_families,
        publications,
        look_map,
        completed_outer,
        last_body_decrement,
        evaluations,
        remaining,
        outer_iterations,
        exhausted,
        last_change,
        last_body_plateau,
        joint_certificate,
        joint_converged,
        joint_states: joint_states.into_iter().map(Into::into).collect(),
        fixed_endpoint,
        probes_bound,
        held_out_refit_failed,
    };
    (start, publication_error)
}

fn finish_recipe(
    input: &HierInput,
    options: &HierOptions,
    start: &RecipeStart,
    publication_error: Option<FitError>,
) -> Result<HierarchicalFit> {
    let RecipeStart {
        ref state_indices,
        ref groups,
        ref gauges,
        ref designated,
        body_states: ref native_body_states,
        ref firmware,
        native_families: ref native_results,
        ref publications,
        ref look_map,
        completed_outer,
        mut last_body_decrement,
        mut evaluations,
        mut remaining,
        outer_iterations,
        mut exhausted,
        last_change,
        last_body_plateau,
        joint_certificate,
        joint_converged,
        ref joint_states,
        probes_bound,
        held_out_refit_failed,
        ..
    } = *start;
    let mut converged = joint_converged;
    let native_body_certificate = joint_certificate;
    let native_body_certified = joint_converged;
    let family_certificate = joint_certificate;
    let certified_families = joint_converged;
    let (native_realization_states, contributors, mut sigma) = start.unpack_rows(input, options);
    let native_sigma = sigma.clone();
    let mut body_states = native_body_states.clone();
    let mut realization_states = native_realization_states.clone();

    let recipe = has_recipe(&input.bodies);
    let response_lambdas = input
        .families
        .iter()
        .filter_map(|family| {
            native_results
                .get(&family.target.family)
                .map(|result| (family.target.clone(), result.lambdas))
        })
        .collect();
    let mut recipe_infeasible = false;
    let mut recipe_options = options.clone();
    if recipe {
        recipe_options
            .pinned_native_exposures
            .extend(pin_native_exposures(
                input,
                state_indices,
                &native_realization_states,
                &options.fit,
            ));
    }
    if recipe {
        let stage = fit_recipe_stage(
            input,
            state_indices,
            groups,
            gauges,
            designated,
            &mut realization_states,
            &mut body_states,
            look_map,
            firmware,
            &mut sigma,
            &contributors,
            &recipe_options,
            &mut remaining,
            &mut evaluations,
            &response_lambdas,
            None,
        )?;
        exhausted |= stage.exhausted;
        recipe_infeasible = stage.infeasible;
        last_body_decrement = stage.decrement;
    }
    if exhausted || recipe_infeasible {
        converged = false;
    }

    let body_certificate = if !recipe {
        joint_certificate
    } else {
        (!recipe_infeasible).then(|| {
            certify_bodies(
                input,
                state_indices,
                &body_states,
                &realization_states,
                look_map,
                firmware,
                groups,
                gauges,
                designated,
                &sigma,
                &contributors,
                &recipe_options,
                recipe,
                &mut remaining,
                &response_lambdas,
            )
        })
    };
    let published_body_certified =
        body_certificate.is_some_and(|report| report.certificate.is_certified_stationary());
    if let Some(bounds) = body_certificate.and_then(|report| report.bounds) {
        last_body_decrement = Some(bounds.upper.get());
    }
    let certified_body = native_body_certified && published_body_certified;
    let numerically_converged = converged && certified_families && certified_body && probes_bound;
    if crate::fit::fit_diag() {
        eprintln!(
            "hier converge terms converged {converged} families {certified_families} body {certified_body} probes {probes_bound} numerically {numerically_converged} outer {} completed {completed_outer} change {last_change:.3e} body_plateau {last_body_plateau} exhausted {exhausted} body_decrement {:?}",
            outer_iterations, last_body_decrement
        );
    }
    tracing::info!(
        converged,
        certified_families,
        certified_body,
        probes_bound,
        numerically_converged,
        outer_iterations,
        evaluations,
        last_change,
        exhausted,
        recipe_infeasible,
        "hierarchical fit finished"
    );
    if let Some(error) = publication_error {
        return Err(error);
    }

    let mut families = Vec::new();
    let mut firmware_arms = Vec::new();
    let endpoint = conditional_firmware::FamilyEndpoint {
        certified: certified_families,
        state_indices,
        body_states: native_body_states,
        realization_states: &native_realization_states,
        looks: look_map,
        groups,
        gauges,
        designated,
        sigma: &native_sigma,
        contributors: &contributors,
    };
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(result) = native_results.get(family_id) else {
            continue;
        };
        let designated_body = family_designated(&input.bodies, groups, gauges, family_id);
        let pool = family_pool(
            family_id,
            None,
            &input.bodies,
            state_indices,
            native_body_states,
            &native_realization_states,
            false,
            true,
            designated_body.as_deref(),
            firmware,
            &options.fit,
        );
        firmware_arms.extend(family_firmware_arms(
            family_id,
            &pool,
            firmware,
            &input.bodies,
            &endpoint,
            options,
            &mut remaining,
        )?);
        let mut provenance = Vec::new();
        for (body_index, body) in input.bodies.iter().enumerate() {
            for (realization_index, realization) in body.realizations.iter().enumerate() {
                if &realization.target.family != family_id {
                    continue;
                }
                if !realization
                    .images
                    .iter()
                    .any(|tag| tag.image.intent == ImageIntent::Native)
                {
                    continue;
                }
                let state_index = state_indices[body_index][realization_index];
                provenance.push(look_provenance(
                    body,
                    &native_body_states[body_index],
                    realization,
                    &native_realization_states[state_index],
                ));
            }
        }
        let clip_k = if start.fixed_endpoint {
            result.clip_k
        } else {
            REFERENCE_CLIP_K
        };
        let mut look = look_map
            .get(family_id)
            .cloned()
            .unwrap_or_else(Look::colorimetric);
        look.clip.k = clip_k;
        let FamilyPublication {
            probes,
            probe_covariance_absence,
            density,
            output_space,
            held_out,
            holdout_measurements,
        } = publications[family_id].clone();
        families.push(FamilyParameters {
            target: family.target.clone(),
            look,
            firmware: family_firmware_offsets(&pool.firmware, firmware),
            probes,
            probe_covariance_absence,
            density,
            clip_k,
            output_space,
            provenance,
            pool: pool.images,
            groups: pool.groups,
            theta: result.theta.clone(),
            lambdas: result.lambdas,
            held_out,
            holdout_measurements,
        });
    }

    let recipe_fitted = recipe && !recipe_infeasible && !exhausted;
    let bodies_out = input
        .bodies
        .iter()
        .zip(body_states.iter())
        .map(|(body, state)| body_parameters(body, state))
        .collect();
    let mut realizations_out = Vec::new();
    let mut state_index = 0usize;
    for body in &input.bodies {
        for realization in &body.realizations {
            realizations_out.push(realization_parameters(
                realization,
                &realization_states[state_index],
                recipe_fitted,
                &recipe_options,
            ));
            state_index += 1;
        }
    }
    let mut diagnostics = diagnostics(
        evaluations,
        outer_iterations,
        &contributors,
        &sigma,
        numerically_converged,
        Certificates {
            family: family_certificate,
            body: body_certificate,
            native_body: native_body_certificate,
            body_decrement: last_body_decrement,
        },
        true,
    );
    diagnostics.sample_exclusions = pinned_look_exclusions(&realization_states);
    if recipe_infeasible {
        diagnostics
            .limitations
            .push(HierLimitation::RecipeStageInfeasible);
    }
    if held_out_refit_failed {
        diagnostics
            .limitations
            .push(HierLimitation::HeldOutRefitFailed);
    }
    let state = build_state(
        fingerprint(input, options),
        outer_iterations,
        input,
        native_body_states,
        &native_realization_states,
        &body_states,
        &realization_states,
        recipe_fitted,
        native_results,
        firmware,
        &contributors,
        &sigma,
        last_body_decrement,
        certified_families,
        joint_states.iter().copied().map(Into::into).collect(),
        numerically_converged,
    );
    Ok(HierarchicalFit {
        families,
        bodies: bodies_out,
        realizations: realizations_out,
        captures: start.captures.clone(),
        components: gauges.clone(),
        diagnostics,
        state,
        firmware_arms,
        estimated_noise: start
            .sigma
            .iter()
            .filter_map(|(id, sigma)| start.estimated_noise.contains(id).then_some((*id, *sigma)))
            .collect(),
        native_stage: None,
    })
}

/// Fit realization parameters against pinned family targets without moving them.
pub fn fit_realizations(input: &HierInput, options: &HierOptions) -> Result<RealizationFit> {
    let mut bound_options = options.clone();
    bind_firmware_references(input, &mut bound_options)?;
    let options = &bound_options;
    #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
    let capture = replay::CallCapture::realizations(input, options)?;
    let owner = crate::fit::endpoint::open_from_env()?;
    let result = fit_realizations_impl(input, options);
    let outcome = match &result {
        Ok(fit) => {
            #[cfg(all(feature = "replay", not(target_arch = "wasm32")))]
            if let Some(capture) = capture
                && let Err(error) = capture.finish(fit)
            {
                crate::fit::endpoint::finish(owner, false, "realizations-error")?;
                return Err(error);
            }
            let outcome = realization_outcome(fit);
            if crate::fit::endpoint::enabled() {
                let state = realization_endpoint_state(fit);
                if let Err(error) = crate::fit::endpoint::record_terminal_json(
                    outcome,
                    fit.diagnostics.converged.then_some("stationary"),
                    Some(fit.diagnostics.converged),
                    &state,
                ) {
                    crate::fit::endpoint::finish(owner, false, "realizations-error")?;
                    return Err(error);
                }
            }
            outcome
        }
        Err(_) => "realizations-error",
    };
    crate::fit::endpoint::finish(owner, result.is_ok(), outcome)?;
    result
}

fn fit_realizations_impl(input: &HierInput, options: &HierOptions) -> Result<RealizationFit> {
    fit_realizations_native(input, options, scoped::NativeMode::Legacy, false)
        .map(|(fit, _, _)| fit)
}

fn fit_realizations_native(
    input: &HierInput,
    options: &HierOptions,
    mode: scoped::NativeMode<'_>,
    force_noise_settlement: bool,
) -> Result<(RealizationFit, bool, f64)> {
    validate(input)?;
    if !options.local_firmware.is_empty()
        && (!options.body_pin.fixed()
            || options.local_firmware.len() != 1
            || input.bodies.len() != 1
            || input.bodies[0].realizations.len() != 1
            || !input.bodies[0].realizations.iter().any(|realization| {
                let scope = LocalFirmwareScope {
                    target: realization.target.clone(),
                    realization: realization.id.clone(),
                };
                options.local_firmware.contains(&scope)
                    && realization
                        .images
                        .iter()
                        .any(|tag| tag.image.intent == ImageIntent::Native)
            })
            || options.pinned_native_exposures.iter().any(|entry| {
                options.local_firmware.iter().any(|scope| {
                    scope.target == entry.target && scope.realization == entry.realization
                })
            }))
    {
        return Err(FitError::Hierarchy(
            "local firmware requires one exact nonmember native realization and pinned body calibration".to_string()
        ));
    }
    if !options.pinned_native_exposures.is_empty() {
        let members: BTreeSet<_> = options
            .pinned_native_exposures
            .iter()
            .map(|entry| (&entry.target, &entry.realization))
            .collect();
        let mut bodies = BTreeMap::new();
        for body in &input.bodies {
            for realization in &body.realizations {
                if members.contains(&(&realization.target, &realization.id))
                    && bodies
                        .insert(&realization.target, &body.id)
                        .is_some_and(|previous| previous != &body.id)
                {
                    return Err(FitError::MultiBodyPinnedExposure {
                        target: realization.target.clone(),
                    });
                }
            }
        }
    }
    let mut pinned = Vec::new();
    let mut look_map = BTreeMap::new();
    for family in &input.families {
        let FamilyMode::Pinned(look) = &family.mode else {
            return Err(FitError::Hierarchy(
                "fit_realizations requires pinned family modes".to_string(),
            ));
        };
        pinned.push(PinnedFamily {
            target: family.target.clone(),
            look: (**look).clone(),
        });
        look_map.insert(family.target.family.clone(), (**look).clone());
    }
    for body in &input.bodies {
        for realization in &body.realizations {
            if !pinned
                .iter()
                .any(|family| family.target == realization.target)
            {
                return Err(FitError::Hierarchy(format!(
                    "realization target {} is not a pinned family",
                    realization.target.family
                )));
            }
        }
    }
    let state_indices = state_indices(&input.bodies);
    let groups = components(&input.bodies, &options.fit);
    let bindings = gauge_bindings(
        &input.bodies,
        &groups,
        &options.gauges,
        &options.gauge_scopes,
        &options.fit,
    )?;
    let gauges: Vec<ComponentGauge> = bindings
        .iter()
        .map(|binding| binding.gauge.clone())
        .collect();
    let designated = designated_bodies(&input.bodies, &gauges);
    let contributors = contributors_of(&input.bodies);
    let fingerprint = mode.fingerprint(input, options);
    tracing::info!(
        bodies = input.bodies.len(),
        families = input.families.len(),
        components = groups.len(),
        "realization fit started"
    );
    if let Some(state) = &options.resume
        && !mode.resume_matches(state, input, options)
    {
        return Err(FitError::ResumeMismatch);
    }
    let mut body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
    let mut realization_states: Vec<RealizationState> = input
        .bodies
        .iter()
        .flat_map(|body| {
            body.realizations
                .iter()
                .map(|realization| RealizationState::initial(realization, options.fit.clip_prior.0))
        })
        .collect();
    let mut sigma = if mode.strict() {
        vec![scoped::prior_log_sigma(&options.fit); contributors.len()]
    } else {
        initial_sigma(&contributors)
    };
    let mut firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]> =
        options.firmware.iter().cloned().collect();
    let mut family_theta = BTreeMap::new();
    let mut family_lambdas = BTreeMap::new();
    let mut family_final_state = BTreeMap::new();
    let mut completed_outer = 0usize;
    let mut last_body_decrement = None;
    if let Some(state) = &options.resume {
        completed_outer = state.outer_iterations;
        resume_states(
            input,
            &state_indices,
            state,
            ResumeTargets {
                body_states: &mut body_states,
                realization_states: &mut realization_states,
                sigma: &mut sigma,
                firmware: &mut firmware,
                family_theta: &mut family_theta,
                family_lambdas: &mut family_lambdas,
                family_final_state: &mut family_final_state,
            },
        );
    }
    let resumed_firmware = if options.resume.is_some() {
        core::mem::take(&mut firmware)
    } else {
        BTreeMap::new()
    };
    firmware = options.firmware.iter().cloned().collect();
    let mut should_profile = false;
    for (id, sigma) in contributors.iter().zip(&mut sigma) {
        if let Some(value) = options.pinned_sigma.get(id) {
            *sigma = *value;
        } else {
            should_profile = true;
        }
    }
    apply_body_pin(input, options, &mut body_states)?;
    for (body_index, body) in input.bodies.iter().enumerate() {
        for (index, realization) in body.realizations.iter().enumerate() {
            let scope = LocalFirmwareScope {
                target: realization.target.clone(),
                realization: realization.id.clone(),
            };
            if options.local_firmware.contains(&scope) {
                firmware.retain(|key, _| {
                    key.family != realization.target.family || key.realization != realization.id
                });
                realization_states[state_indices[body_index][index]].local_firmware =
                    Some(conditional_firmware::initial_local_state(
                        realization,
                        &body_states[body_index],
                        options,
                        &resumed_firmware,
                    )?);
            }
        }
    }
    if !options.body_pin.fixed() {
        for (component, members) in groups.iter().enumerate() {
            for &index in members {
                enforce_body_gauge(
                    &mut body_states[index],
                    &input.bodies[index].id,
                    &gauges[component],
                    designated[index],
                    options,
                );
            }
        }
    }
    for (body_index, body) in input.bodies.iter().enumerate() {
        for (index, realization) in body.realizations.iter().enumerate() {
            realization_states[state_indices[body_index][index]]
                .pinned_look_exclusions
                .resize_with(realization.images.len(), || None);
        }
    }
    let warm = has_warm_start(input, options);
    let mut outer_iterations = completed_outer;
    let mut evaluations = 0usize;
    let mut remaining = options.fit.sweep_budget;
    let unresolved = |termination| StationarityReport {
        origin: CertificateOrigin::PostFitRecertification,
        certificate: StationarityCertificate::Unresolved { termination },
        work: None,
        bounds: None,
    };
    let certify = |body_states: &[BodyState],
                   realization_states: &[RealizationState],
                   sigma: &[f64],
                   stage,
                   remaining: &mut f64| {
        certify_bodies(
            input,
            &state_indices,
            body_states,
            realization_states,
            &look_map,
            &firmware,
            &groups,
            &gauges,
            &designated,
            sigma,
            &contributors,
            options,
            stage == FitStage::Published,
            remaining,
            &options.pinned_lambdas,
        )
    };
    let apply_gauge = |body_states: &mut [BodyState],
                       realization_states: &[RealizationState],
                       sigma: &[f64],
                       stage,
                       work: &mut TrialWork<'_>| {
        if options.body_pin.fixed() {
            return Ok(true);
        }
        TrialContext {
            input,
            state_indices: &state_indices,
            realization_states,
            groups: &groups,
            gauges: &gauges,
            firmware: &firmware,
            look_map: &look_map,
            contributors: &contributors,
            sigma,
            stage,
            options,
        }
        .apply_pins(body_states, work)
    };
    let mut native_certificate = unresolved(CertificateTermination::WorkLimit);
    let mut profiled_native = BTreeSet::new();
    let mut work_limited = false;
    let mut progressed = false;
    let mut previous_plateau = None::<Nats>;
    let mut polish_limitation = None;
    for sweep in 0..options.fit.max_sweeps.max(1) {
        let iteration = outer_iterations;
        outer_iterations += 1;
        let _outer = tracing::info_span!("outer", iteration).entered();
        tracing::info!("outer iteration started");
        let mut body_decrement = Some(0.0);
        let mut all_plateau = true;
        let mut noise_rows = should_profile.then(|| vec![Vec::new(); contributors.len()]);
        for (component, members) in groups.iter().enumerate() {
            let gauge = &gauges[component];
            for index in members {
                let delta_gauge = if options.body_pin.fixed() {
                    None
                } else {
                    delta_gauge_term(&input.bodies, members, *index, &body_states, gauge)
                };
                let outcome = fit_body(
                    &input.bodies[*index],
                    &state_indices[*index],
                    &mut realization_states,
                    &mut body_states[*index],
                    &look_map,
                    &firmware,
                    gauge,
                    designated[*index],
                    !options.body_pin.fixed(),
                    &sigma,
                    &contributors,
                    options,
                    false,
                    BodyHandoff::Project,
                    &mut remaining,
                    delta_gauge.as_ref(),
                    &options.pinned_lambdas,
                )?;
                tracing::info!(
                    component,
                    body = input.bodies[*index].id.as_str(),
                    status = ?outcome.status,
                    plateau = outcome.plateau,
                    evaluations = outcome.evaluations,
                    "body block fitted"
                );
                evaluations += outcome.evaluations;
                progressed |= outcome.progressed;
                body_decrement = larger_decrement(body_decrement, outcome.decrement);
                all_plateau &= outcome.plateau;
                match outcome.status {
                    BodyStatus::Infeasible => {
                        return Err(if warm && sweep == 0 {
                            FitError::WarmStartOutOfDomain(WarmStartBlock::Body(
                                input.bodies[*index].id.clone(),
                            ))
                        } else {
                            FitError::BodyInverseDomain
                        });
                    }
                    BodyStatus::WorkLimit => {
                        work_limited = true;
                        break;
                    }
                    BodyStatus::Complete => {}
                }
                if let Some(rows) = &mut noise_rows {
                    merge_noise_rows(rows, outcome.pairs);
                }
            }
            if work_limited {
                break;
            }
        }
        last_body_decrement = body_decrement;
        if !work_limited && no_usable_capture(&realization_states) {
            break;
        }
        if work_limited {
            native_certificate = unresolved(CertificateTermination::WorkLimit);
            tracing::info!(stop = "work-limit", "outer iteration finished");
            break;
        }
        let mut noise_settled = true;
        if let Some(rows) = &noise_rows {
            profiled_native.extend(profiled_ids(&contributors, rows));
            let before =
                (force_noise_settlement || mode.strict() || !options.local_firmware.is_empty())
                    .then(|| sigma.clone());
            update_sigma(&mut sigma, rows, &options.fit);
            if let Some(before) = before {
                noise_settled = before
                    .iter()
                    .zip(&sigma)
                    .all(|(a, b)| (a - b).abs() <= 1e-6);
            }
        }
        let pinned = apply_gauge(
            &mut body_states,
            &realization_states,
            &sigma,
            FitStage::Native,
            &mut TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            },
        )?;
        if !noise_settled {
            native_certificate = unresolved(CertificateTermination::WorkLimit);
            previous_plateau = None;
            continue;
        }
        native_certificate = if pinned {
            certify(
                &body_states,
                &realization_states,
                &sigma,
                FitStage::Native,
                &mut remaining,
            )
        } else {
            unresolved(CertificateTermination::InvalidObjective)
        };
        tracing::info!(certificate = ?native_certificate.certificate, "outer iteration finished");
        if native_certificate
            .bounds
            .is_some_and(|bounds| bounds.upper.get() <= CONDITIONAL_POLISH_NATS)
            || matches!(
                native_certificate.certificate,
                StationarityCertificate::Unresolved {
                    termination: CertificateTermination::WorkLimit,
                }
            )
        {
            break;
        }
        if let Some(limitation) = polish_plateau(
            &mut previous_plateau,
            all_plateau,
            &native_certificate,
            iteration,
        ) {
            tracing::info!(?limitation, "native realization polish stopped");
            polish_limitation = Some(limitation);
            break;
        }
    }
    let native_not_attempted = !work_limited && no_usable_capture(&realization_states);
    let native_body_certified = native_certificate.certificate.is_certified_stationary();
    let local_firmware = conditional_firmware::assess_local_firmware(
        input,
        &state_indices,
        &body_states,
        &realization_states,
        &look_map,
        &firmware,
        &groups,
        &gauges,
        &designated,
        &sigma,
        &contributors,
        options,
        native_body_certified,
        &mut remaining,
    )?;
    let mut body_certificate = Some(native_certificate);
    let mut recipe_infeasible = false;
    let mut recipe_not_attempted = false;
    let mut published_sigma = None;
    let mut profiled_published = BTreeSet::new();
    let native_snapshot =
        if (native_body_certified || native_not_attempted) && has_recipe(&input.bodies) {
            let snapshot = (body_states.clone(), realization_states.clone());
            for (state, report) in realization_states.iter_mut().zip(&local_firmware) {
                if let Some(local) = &mut state.local_firmware {
                    local.offsets.retain(|key, _| {
                        report
                            .entries
                            .iter()
                            .any(|entry| &entry.firmware == key && entry.offset.is_some())
                    });
                }
            }
            for (realization, state) in input
                .bodies
                .iter()
                .flat_map(|body| &body.realizations)
                .zip(&mut realization_states)
            {
                if realization
                    .images
                    .iter()
                    .any(|image| image.image.intent == ImageIntent::Recipe)
                    && !state.pinned_look_exclusions.iter().flatten().any(|entry| {
                        realization.images[entry.record.image].image.intent == ImageIntent::Native
                            && entry.record.unusable.is_none()
                    })
                {
                    let eligibility = core::mem::take(&mut state.pinned_look_exclusions);
                    let local = state.local_firmware.take();
                    *state = if let Some(fallback) =
                        options.native_recipe_fallbacks.iter().find(|fallback| {
                            fallback.id == realization.id && fallback.target == realization.target
                        }) {
                        let mut restored =
                            RealizationState::from_warm(&fallback.state, realization);
                        restored.response.clone_from(&fallback.state.response);
                        restored
                    } else {
                        RealizationState::initial(realization, options.fit.clip_prior.0)
                    };
                    state.pinned_look_exclusions = eligibility;
                    state.local_firmware = local;
                }
                if let Some(previous) = options.resume.as_ref().and_then(|resume| {
                    resume.published_realizations.iter().find(|entry| {
                        entry.id == realization.id && entry.target == realization.target
                    })
                }) {
                    for (index, image) in realization.images.iter().enumerate() {
                        if image.image.intent == ImageIntent::Recipe
                            && let Some(Some(record)) = previous.pinned_look_exclusions.get(index)
                        {
                            state.pinned_look_exclusions[index] = Some(record.clone());
                        }
                    }
                }
            }
            let scales = published_sigma.insert(sigma.clone());
            let stage = if !options.local_firmware.is_empty()
                && all_recipe_captures_unusable(input, &realization_states)
            {
                RecipeStage {
                    decrement: None,
                    exhausted: false,
                    infeasible: false,
                }
            } else {
                fit_recipe_stage(
                    input,
                    &state_indices,
                    &groups,
                    &gauges,
                    &designated,
                    &mut realization_states,
                    &mut body_states,
                    &look_map,
                    &firmware,
                    scales,
                    &contributors,
                    options,
                    &mut remaining,
                    &mut evaluations,
                    &options.pinned_lambdas,
                    should_profile.then_some(&mut profiled_published),
                )?
            };
            last_body_decrement = stage.decrement;
            work_limited = stage.exhausted;
            recipe_infeasible = stage.infeasible;
            recipe_not_attempted =
                !work_limited && all_recipe_captures_unusable(input, &realization_states);
            if recipe_not_attempted {
                body_states.clone_from(&snapshot.0);
                for (state, native) in realization_states.iter_mut().zip(&snapshot.1) {
                    let eligibility = core::mem::take(&mut state.pinned_look_exclusions);
                    state.clone_from(native);
                    state.pinned_look_exclusions = eligibility;
                }
            }
            body_certificate = if recipe_infeasible || recipe_not_attempted {
                None
            } else if work_limited {
                Some(unresolved(CertificateTermination::WorkLimit))
            } else {
                Some(certify(
                    &body_states,
                    &realization_states,
                    scales,
                    FitStage::Published,
                    &mut remaining,
                ))
            };
            Some(snapshot)
        } else {
            None
        };
    let numerically_converged = (native_body_certified
        || (native_not_attempted && native_snapshot.is_some()))
        && body_certificate.is_some_and(|report| report.certificate.is_certified_stationary());
    let recipe_fitted = native_snapshot.is_some() && numerically_converged;
    if let Some(bounds) = body_certificate.and_then(|report| report.bounds) {
        last_body_decrement = Some(bounds.upper.get());
    }
    tracing::info!(
        native_body_certified,
        numerically_converged,
        outer_iterations,
        evaluations,
        work_limited,
        recipe_infeasible,
        "realization fit finished"
    );
    let (native_body_states, native_realization_states) = native_snapshot.as_ref().map_or(
        (body_states.as_slice(), realization_states.as_slice()),
        |(bodies, realizations)| (bodies.as_slice(), realizations.as_slice()),
    );
    let bodies_out = input
        .bodies
        .iter()
        .zip(body_states.iter())
        .map(|(body, state)| body_parameters(body, state))
        .collect();
    let mut realizations_out = Vec::new();
    let mut state_index = 0usize;
    for body in &input.bodies {
        for realization in &body.realizations {
            let mut parameters = realization_parameters(
                realization,
                &realization_states[state_index],
                recipe_fitted,
                options,
            );
            if !options.local_firmware.is_empty() && native_snapshot.is_some() {
                parameters.native_sample_counts = realization_sample_counts(
                    realization,
                    &native_realization_states[state_index],
                    FitStage::Native,
                    options,
                );
            }
            realizations_out.push(parameters);
            state_index += 1;
        }
    }
    let mut diagnostics = diagnostics(
        evaluations,
        outer_iterations,
        &contributors,
        &sigma,
        numerically_converged,
        Certificates {
            family: None,
            body: body_certificate,
            native_body: (!native_not_attempted).then_some(native_certificate),
            body_decrement: last_body_decrement,
        },
        false,
    );
    diagnostics.sample_exclusions = pinned_look_exclusions(&realization_states);
    if native_not_attempted {
        diagnostics.native_not_fitted = Some(looklab_schema::NotFittedReason::NoUsableCapture);
    }
    if (native_not_attempted && native_snapshot.is_none()) || recipe_not_attempted {
        diagnostics.not_fitted = Some(looklab_schema::NotFittedReason::NoUsableCapture);
        diagnostics.limitations.clear();
        diagnostics.body_certificate = None;
        diagnostics.native_body_certificate = (!native_not_attempted).then_some(native_certificate);
    }
    if let Some(limitation) = polish_limitation {
        diagnostics.limitations.push(limitation);
    }
    if recipe_infeasible && !recipe_not_attempted {
        diagnostics
            .limitations
            .push(HierLimitation::RecipeStageInfeasible);
    }
    for (realization, state) in input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .zip(native_realization_states)
    {
        if let Some(local) = &state.local_firmware {
            for (key, offset) in &local.offsets {
                if realization.images.iter().enumerate().any(|(i, tag)| {
                    tag.firmware == *key
                        && tag.image.intent == ImageIntent::Native
                        && state
                            .pinned_look_exclusions
                            .get(i)
                            .and_then(Option::as_ref)
                            .is_some_and(|entry| {
                                entry.record.unusable.is_none() && entry.record.used > 0
                            })
                }) {
                    firmware.insert(realization.firmware_key(key), *offset);
                }
            }
        } else if let Some(reference) = realization.firmware_reference(options)
            && realization.images.iter().enumerate().any(|(i, tag)| {
                tag.firmware == reference
                    && tag.image.intent == ImageIntent::Native
                    && state
                        .pinned_look_exclusions
                        .get(i)
                        .and_then(Option::as_ref)
                        .is_some_and(|entry| {
                            entry.record.unusable.is_none() && entry.record.used > 0
                        })
            })
        {
            firmware
                .entry(realization.firmware_key(&reference))
                .or_insert([0.0; 2]);
        }
    }
    let state = build_state(
        fingerprint,
        outer_iterations,
        input,
        native_body_states,
        native_realization_states,
        &body_states,
        &realization_states,
        recipe_fitted,
        &BTreeMap::new(),
        &firmware,
        &contributors,
        &sigma,
        last_body_decrement,
        true,
        Vec::new(),
        numerically_converged,
    );
    let fit = RealizationFit {
        families: pinned,
        bodies: bodies_out,
        realizations: realizations_out,
        captures: options.pinned_captures.clone(),
        gauges: bindings,
        diagnostics,
        state,
        local_firmware,
        profiled_sigma: contributors
            .iter()
            .copied()
            .zip(sigma)
            .filter(|(id, _)| profiled_native.contains(id))
            .collect(),
        published_profiled_sigma: published_sigma.filter(|_| recipe_fitted).map(|scales| {
            contributors
                .iter()
                .copied()
                .zip(scales)
                .filter(|(id, _)| profiled_published.contains(id))
                .collect()
        }),
    };
    Ok((fit, progressed, remaining))
}

/// Evaluate the restricted objective, omitting priors on fixed coordinates.
#[cfg(any(test, all(feature = "replay", not(target_arch = "wasm32"))))]
pub fn realization_objective_nats(
    input: &HierInput,
    options: &HierOptions,
    point: &[RealizationResume],
    stage: FitStage,
) -> Result<f64> {
    let mut looks = BTreeMap::new();
    for family in &input.families {
        let FamilyMode::Pinned(look) = &family.mode else {
            return Err(FitError::Hierarchy(
                "objective requires pinned Looks".to_owned(),
            ));
        };
        looks.insert(family.target.family.clone(), look.as_ref().clone());
    }
    if !options.body_pin.fixed() {
        return Err(FitError::Hierarchy(
            "objective requires pinned bodies".to_owned(),
        ));
    }
    let mut bodies: Vec<_> = input.bodies.iter().map(BodyState::initial).collect();
    apply_body_pin(input, options, &mut bodies)?;
    let mut states = Vec::new();
    for realization in input.bodies.iter().flat_map(|body| &body.realizations) {
        let entry = point
            .iter()
            .find(|entry| entry.id == realization.id && entry.target == realization.target)
            .filter(|entry| entry.state.nuisances.len() == realization.images.len())
            .ok_or_else(|| {
                FitError::Hierarchy("objective point has different realization rows".to_owned())
            })?;
        let mut state = RealizationState::from_warm(&entry.state, realization);
        state.response.clone_from(&entry.state.response);
        state
            .pinned_look_exclusions
            .clone_from(&entry.pinned_look_exclusions);
        states.push(state);
    }
    let indices = state_indices(&input.bodies);
    let contributors = contributors_of(&input.bodies);
    let mut sigma: Vec<_> = contributors
        .iter()
        .map(|id| {
            options
                .pinned_sigma
                .get(id)
                .copied()
                .unwrap_or_else(|| libm::log(1.5))
        })
        .collect();
    let firmware = options.firmware.iter().cloned().collect();
    let mut objectives = Vec::new();
    for (index, body) in input.bodies.iter().enumerate() {
        let body_state = &mut bodies[index];
        let gauge = ComponentGauge {
            designated: body.transform.body().clone(),
            exposure_mode: body.default_mode,
            wb_mode: body.default_wb_mode,
            anchored_delta: body.anchored(),
        };
        let objective = build_body_objective(
            body,
            &indices[index],
            &mut states,
            body_state,
            &gauge,
            true,
            false,
            options,
            stage == FitStage::Published,
            true,
            &options.pinned_lambdas,
        )?;
        let precision = body
            .transform
            .covariance()
            .precision()
            .map_err(|error| FitError::Hierarchy(format!("delta prior: {error}")))?;
        objectives.push((objective, precision));
    }
    let evaluate =
        |sigma: &[f64], mut profile_rows: Option<&mut [Vec<SigmaSample>]>| -> Result<f64> {
            let mut cost = 0.0;
            for ((body, body_state), (objective, precision)) in
                input.bodies.iter().zip(&bodies).zip(&objectives)
            {
                let passes = body_pass_objective(
                    objective,
                    body,
                    body_state,
                    |index| &states[index],
                    &looks,
                    &firmware,
                    sigma,
                    &contributors,
                    options,
                    precision,
                    true,
                    None,
                )?;
                for pass in passes {
                    if pass.infeasible {
                        return Err(FitError::BodyInverseDomain);
                    }
                    cost += pass.cost;
                    if let Some(rows) = &mut profile_rows {
                        merge_noise_rows(rows, pass.pairs);
                    }
                }
            }
            Ok(cost)
        };
    if contributors
        .iter()
        .all(|id| options.pinned_sigma.contains_key(id))
    {
        return evaluate(&sigma, None);
    }
    let mut rows = vec![Vec::new(); contributors.len()];
    evaluate(&sigma, Some(&mut rows))?;
    update_sigma(&mut sigma, &rows, &options.fit);
    let (a, b) = options.fit.sigma_prior;
    let prior: f64 = rows
        .iter()
        .zip(&sigma)
        .filter(|(rows, _)| !rows.is_empty())
        .map(|(_, sigma)| 2.0 * a * sigma + b * libm::exp(-2.0 * sigma))
        .sum();
    Ok(evaluate(&sigma, None)? + prior)
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[cfg(feature = "synth")]
    #[test]
    fn a_conditional_fit_profiles_only_noise_missing_from_its_pin() {
        let data = crate::synth::multi_body(&crate::synth::MultiBodyConfig {
            bodies: 1,
            images_per_body: 2,
            samples_per_image: 20,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            noise_ucs: 0.15,
            ..crate::synth::MultiBodyConfig::default()
        });
        let mut input = data.body_data();
        let family = &mut input.families[0];
        family.mode =
            FamilyMode::Pinned(Box::new(data.truth(&family.target.family).unwrap().clone()));
        let body = &mut input.bodies[0];
        let pinned = ContributorId(3);
        let unknown = ContributorId(7);
        body.realizations[0].images[0].image.contributor = pinned;
        body.realizations[0].images[1].image.contributor = unknown;
        let options = HierOptions {
            pinned_sigma: BTreeMap::from([(pinned, 0.2)]),
            body_pin: BodyPin::Native(vec![BodyResume {
                id: body.id.clone(),
                state: BodyWarmStart {
                    delta: data.bodies[0].truth_delta,
                    exposure: Vec::new(),
                    wb: Vec::new(),
                },
            }]),
            ..HierOptions::default()
        };
        let fitted = fit_realizations(&input, &options).unwrap();
        assert!(
            fitted.numerically_publishable(),
            "{:?}",
            fitted.diagnostics.limitations
        );
        assert!(fitted.state.sigma.contains(&(pinned, libm::exp(0.2))));
        assert!(!fitted.profiled_sigma.contains_key(&pinned));
        let profiled = fitted.profiled_sigma[&unknown];
        assert!((profiled - libm::log(1.5)).abs() > 0.05, "{profiled}");
        let mut changed = options;
        changed.resume = Some(fitted.state);
        changed.pinned_sigma.insert(pinned, -0.2);
        assert!(matches!(
            fit_realizations(&input, &changed),
            Err(FitError::ResumeMismatch)
        ));
    }

    #[cfg(feature = "synth")]
    #[test]
    fn nonmember_conditional_exposure_origin_is_only_the_free_body_mode() {
        let data = crate::synth::multi_body(&crate::synth::MultiBodyConfig {
            bodies: 1,
            images_per_body: 4,
            samples_per_image: 40,
            look_families: 1,
            exposure_modes: 2,
            wb_modes: 1,
            firmware: 1,
            noise_ucs: 0.1,
            ..crate::synth::MultiBodyConfig::default()
        });
        let mut input = data.body_data();
        let family = &mut input.families[0];
        family.mode =
            FamilyMode::Pinned(Box::new(data.truth(&family.target.family).unwrap().clone()));
        let body = &mut input.bodies[0];
        let reference = body.default_mode;
        for tag in &mut body.realizations[0].images {
            if tag.image.exposure_mode == reference {
                tag.image.exposure_hint += 0.3;
            }
        }
        let options = HierOptions {
            pinned_sigma: BTreeMap::from([(ContributorId(0), libm::log(0.15))]),
            ..HierOptions::default()
        };
        let fit = fit_realizations(&input, &options).unwrap();
        assert!(
            fit.numerically_publishable(),
            "{:?}",
            fit.diagnostics.limitations
        );
        let mut sums = [0.0; 2];
        for (tag, nuisance) in input.bodies[0].realizations[0]
            .images
            .iter()
            .zip(&fit.realizations[0].images)
        {
            sums[usize::from(tag.image.exposure_mode != reference)] +=
                nuisance.exposure - tag.image.exposure_hint;
        }
        assert!(sums[1].abs() < 1e-10, "free body-mode sum {}", sums[1]);
        assert!(sums[0].abs() > 0.1, "fixed reference mode sum {}", sums[0]);
    }

    #[test]
    fn frozen_polish_reports_the_certificate_verdict_and_bound() {
        let report = |upper: f64| {
            let energy = Nats::checked(upper).unwrap();
            StationarityReport {
                origin: CertificateOrigin::PostFitRecertification,
                certificate: if upper <= fit::STATIONARY_DECREMENT_NATS {
                    StationarityCertificate::CertifiedStationary { upper: energy }
                } else {
                    StationarityCertificate::CertifiedNonstationary { lower: energy }
                },
                work: None,
                bounds: Some(StationarityBounds {
                    lower: energy,
                    upper: energy,
                }),
            }
        };
        let mut previous = None;
        assert!(polish_plateau(&mut previous, true, &report(0.0003), 1).is_none());
        assert!(polish_plateau(&mut previous, true, &report(0.0002), 2).is_none());
        assert!(polish_plateau(&mut previous, false, &report(0.0002), 3).is_none());
        assert!(polish_plateau(&mut previous, true, &report(0.0002), 4).is_none());
        let upper = Nats::checked(0.0002).unwrap();
        assert_eq!(
            polish_plateau(&mut previous, true, &report(0.0002), 5),
            Some(HierLimitation::PolishPlateau {
                upper,
                iteration: 5,
            })
        );
        let mut previous = None;
        let upper = Nats::checked(0.002).unwrap();
        assert!(polish_plateau(&mut previous, true, &report(0.002), 1).is_none());
        assert_eq!(
            polish_plateau(&mut previous, true, &report(0.002), 2),
            Some(HierLimitation::PlateauAboveTolerance {
                upper,
                iteration: 2,
            })
        );
    }

    #[test]
    fn firmware_derivatives_sum_only_shifted_look_coefficients() {
        let layout = Layout::new(1, 0, 1);
        let columns = [
            layout.tone_c0,
            layout.tone_beta.start,
            layout.g.start,
            layout.g.start + S_COEFS,
            layout.g.start + S_COEFS + VOLUME_COEFS,
            layout.images.start,
        ];
        let jac = Jac {
            cols: columns.map(|column| column as u32).to_vec(),
            derivs: (1..=6).map(|value| [value as f64; 3]).collect(),
            ..Jac::default()
        };
        let axes: Vec<_> = (1..=6).map(|value| [value as f64; DOMAIN_AXES]).collect();
        let mut map = vec![u32::MAX; layout.total];
        map[layout.images.start] = 0;
        let mut buffer = Vec::new();
        body_derivatives(&mut buffer, &jac, &axes, &map, &layout, Some([1, 2]));
        assert_eq!(
            buffer,
            vec![
                (0, [6.0; 3], [6.0; DOMAIN_AXES]),
                (1, [1.0; 3], [1.0; DOMAIN_AXES]),
                (2, [7.0; 3], [7.0; DOMAIN_AXES]),
            ]
        );
    }

    #[test]
    fn local_steps_write_to_original_image_indices() {
        let layout = BodyLayout {
            delta: [0, 1, 2, 3, 4, 5],
            xi: Vec::new(),
            omega: Vec::new(),
            mode_ids: Vec::new(),
            wb_ids: Vec::new(),
            fixed: false,
            delta_free: true,
            clip: 6,
            image: vec![[7, 8, 9]],
            active: vec![1],
            capture_prior_weights: vec![1.0],
            exposure_weights: Vec::new(),
            response: Vec::new(),
            response_lower: Vec::new(),
            firmware: Vec::new(),
            total: 10,
            offset: 0,
        };
        let mut state = RealizationState {
            clip: 0.03,
            nuisances: vec![[0.0; 3]; 2],
            response: None,
            response_covariance: None,
            coefficients: Vec::new(),
            damping: 1e-3,
            local_firmware: None,
            pinned_look_exclusions: Vec::new(),
        };
        let mut step = vec![0.0_f64; 4];
        step[1] = 1.0;
        apply_local_step(&layout, &mut state, &step, 1.0);
        assert!((state.nuisances[1][0] - 1.0).abs() < 1e-12);
        assert_eq!(state.nuisances[0][0], 0.0);
    }

    #[test]
    fn a_box_normal_gradient_only_leaves_the_model_when_its_sign_is_certain() {
        let layout = BodyLayout {
            delta: [0; 6],
            xi: Vec::new(),
            omega: Vec::new(),
            mode_ids: Vec::new(),
            wb_ids: Vec::new(),
            fixed: true,
            delta_free: false,
            clip: 0,
            image: Vec::new(),
            active: Vec::new(),
            capture_prior_weights: Vec::new(),
            exposure_weights: Vec::new(),
            response: Vec::new(),
            response_lower: Vec::new(),
            firmware: Vec::new(),
            total: 1,
            offset: 0,
        };
        let mut pass = BodyPass {
            gradient: vec![1000.0],
            hessian: vec![1.0],
            gradient_error: vec![1.0],
            hessian_abs: vec![1.0],
            hessian_terms: 1,
            cost: 0.0,
            pairs: Vec::new(),
            infeasible: false,
        };
        let bound = Bound {
            lower: 0.0,
            upper: 1.0,
        };
        hold_body_bound(&mut pass, 0, 0.0, bound, 1);
        let report = certify_body_pass(
            std::slice::from_ref(&pass),
            std::slice::from_ref(&layout),
            &[],
            &[vec![1.0]],
        );
        assert!(report.bounds.unwrap().upper.get() <= CONDITIONAL_POLISH_NATS);

        pass.gradient[0] = 0.5;
        pass.gradient_error[0] = 1.0;
        pass.hessian_abs[0] = 1.0;
        hold_body_bound(&mut pass, 0, 0.0, bound, 1);
        let report = certify_body_pass(&[pass], &[layout], &[], &[vec![1.0]]);
        // The exact gradient may be -0.5, allowing a feasible decrement of 1/8.
        assert!(report.bounds.unwrap().upper.get() >= 0.125);
    }

    #[test]
    fn a_nonzero_body_gradient_is_not_certified_stationary() {
        let layout = BodyLayout {
            delta: [0, 1, 2, 3, 4, 5],
            xi: Vec::new(),
            omega: Vec::new(),
            mode_ids: Vec::new(),
            wb_ids: Vec::new(),
            fixed: false,
            delta_free: true,
            clip: 6,
            image: Vec::new(),
            active: Vec::new(),
            capture_prior_weights: Vec::new(),
            exposure_weights: Vec::new(),
            response: Vec::new(),
            response_lower: Vec::new(),
            firmware: Vec::new(),
            total: 6,
            offset: 0,
        };
        let mut pass = BodyPass {
            gradient: vec![0.0_f64; 6],
            hessian: vec![0.0_f64; 36],
            gradient_error: vec![0.0_f64; 6],
            hessian_abs: vec![1.0_f64; 6],
            hessian_terms: 1,
            cost: 0.0,
            pairs: Vec::new(),
            infeasible: false,
        };
        for index in 0..6 {
            pass.hessian[index * 6 + index] = 1.0;
        }
        pass.gradient[0] = 1.0;
        let report = certify_body_pass(&[pass], &[layout], &[1.0; 6], &[]);
        assert!(
            matches!(
                report.certificate,
                StationarityCertificate::CertifiedNonstationary { .. }
            ),
            "nonzero gradient certified stationary: {:?}",
            report.certificate
        );
    }

    #[test]
    fn energy_enclosure_includes_first_order_hessian_error() {
        let layout = BodyLayout {
            delta: [0, 1, 2, 3, 4, 5],
            xi: Vec::new(),
            omega: Vec::new(),
            mode_ids: Vec::new(),
            wb_ids: Vec::new(),
            fixed: false,
            delta_free: true,
            clip: 6,
            image: Vec::new(),
            active: Vec::new(),
            capture_prior_weights: Vec::new(),
            exposure_weights: Vec::new(),
            response: Vec::new(),
            response_lower: Vec::new(),
            firmware: Vec::new(),
            total: 6,
            offset: 0,
        };
        let mut pass = BodyPass {
            gradient: vec![0.0_f64; 6],
            hessian: vec![0.0_f64; 36],
            gradient_error: vec![0.0_f64; 6],
            hessian_abs: vec![0.0_f64; 6],
            hessian_terms: 1,
            cost: 0.0,
            pairs: Vec::new(),
            infeasible: false,
        };
        for index in 0..6 {
            pass.hessian[index * 6 + index] = 1.0;
        }
        pass.gradient[0] = -1.0;
        pass.hessian_abs[0] = 1.0e12;
        let report = certify_body_pass(&[pass], &[layout], &[1.0; 6], &[]);
        let bounds = report.bounds.expect("energy bounds computed");
        assert!(
            bounds.upper.get() >= 0.5 + 1.0e-4,
            "first-order Hessian accumulation error missing from upper bound: {}",
            bounds.upper.get()
        );
    }

    #[test]
    fn legacy_endpoint_look_coordinates_are_rewritten() {
        let family = LookId::new("family-0").expect("family id");
        let layout = Layout::with_response(0, 0, 0, 0);
        let mut saved = vec![0.0_f64; layout.total];
        saved[layout.tone_beta.start] = libm::log(libm::expm1(0.75));
        saved[layout.tone_beta.start + 1] = -800.0;
        let restore = |generation: HierStateGeneration| {
            let state = HierState {
                generation,
                fingerprint: HierFingerprint(0),
                outer_iterations: 0,
                bodies: Vec::new(),
                realizations: Vec::new(),
                published_bodies: Vec::new(),
                published_realizations: Vec::new(),
                families: vec![FamilyResume {
                    target: FamilyTargetId {
                        family: family.clone(),
                        version: looklab_schema::TargetVersion::new(1).expect("target version"),
                    },
                    theta: saved.clone(),
                    lambdas: FitOptions::default().initial_lambdas,
                    final_state: Some(FinalStageState::default()),
                }],
                firmware: Vec::new(),
                sigma: Vec::new(),
                body_decrement: None,
                families_certified: false,
                joint: Vec::new(),
                converged: false,
            };
            let input = HierInput {
                families: Vec::new(),
                bodies: Vec::new(),
            };
            let mut firmware = BTreeMap::new();
            let mut family_theta = BTreeMap::new();
            let mut family_lambdas = BTreeMap::new();
            let mut family_final_state = BTreeMap::new();
            resume_states(
                &input,
                &[],
                &state,
                ResumeTargets {
                    body_states: &mut [],
                    realization_states: &mut [],
                    sigma: &mut [],
                    firmware: &mut firmware,
                    family_theta: &mut family_theta,
                    family_lambdas: &mut family_lambdas,
                    family_final_state: &mut family_final_state,
                },
            );
            (
                family_theta.remove(&family).expect("family θ"),
                family_final_state.contains_key(&family),
            )
        };

        assert!(!HierStateGeneration(6).resumable());
        assert!(!HierStateGeneration(5).resumable());
        assert!(!HierStateGeneration(10).resumable());
        let (theta, final_state) = restore(HierStateGeneration(5));
        assert!((theta[layout.tone_beta.start] - 0.75).abs() < 1e-12);
        assert_eq!(theta[layout.tone_beta.start + 1], 0.0);
        assert!(!final_state);

        let (theta, final_state) = restore(HierStateGeneration(11));
        assert_eq!(theta, saved);
        assert!(!final_state);

        let (theta, final_state) = restore(HierStateGeneration::CURRENT);
        assert_eq!(theta, saved);
        assert!(final_state);
    }
}

/// Every operation that moves parameters is a trial on all retained rows.
#[cfg(all(test, feature = "synth"))]
mod feasibility_trial_tests {
    use super::*;
    use looklab_body::BodyPrior;
    use looklab_color::Rgb;
    use looklab_color::ucs::{Ucs, UcsSpace, ucs_to_jmh};
    use looklab_model::soft_clip;
    use looklab_model::solve::{reference_model, ucs_of_xyz};
    use looklab_samples::{SampleFlags, SampleSet};
    use looklab_schema::{SimKey, TargetVersion};

    const SEED: u64 = 0x5eed_0f11;
    const TONE_SHIFT: f64 = -0.4;
    const CLIP_K: f64 = 0.03;

    fn options() -> HierOptions {
        HierOptions {
            fit: FitOptions {
                seed: SEED,
                max_samples_per_image: usize::MAX,
                hessian_samples: usize::MAX,
                max_sweeps: 6,
                sweep_budget: f64::MAX,
                run_gcv: false,
                ..FitOptions::default()
            },
            outer_iterations: 3,
            ..HierOptions::default()
        }
    }

    fn shift_targets(image: &mut FitImage, space: RgbSpace) {
        let out_rgb = image.samples.out_rgb().to_vec();
        let shifted: Vec<[f32; 3]> = out_rgb
            .iter()
            .map(|values| {
                let target = ucs_of_xyz(
                    space.rgb_linear_to_xyz(Rgb::from_array(values.map(|value| value as f64))),
                );
                let moved = Ucs::new(target.j + TONE_SHIFT, target.a, target.b);
                let xyz = reference_model().jmh_to_xyz(ucs_to_jmh(moved, UcsSpace::Ucs));
                let linear = space.xyz_to_rgb_linear(xyz);
                [
                    soft_clip(linear.r, CLIP_K) as f32,
                    soft_clip(linear.g, CLIP_K) as f32,
                    soft_clip(linear.b, CLIP_K) as f32,
                ]
            })
            .collect();
        let mut header = image.samples.header().clone();
        header.n = shifted.len() as u32;
        image.samples = SampleSet::new(
            header,
            image.samples.in_rgb().to_vec(),
            shifted,
            image.samples.density_w().to_vec(),
            image.samples.flags().to_vec(),
        )
        .expect("shifted samples")
        .into();
    }

    /// Rows at the lowest code above the encoding floor, an uncensored output below the clip's
    /// image `c(0; k)` of the floor.
    fn append_black_rows(image: &mut FitImage, count: usize) {
        let near_black = [RgbSpace::Srgb.decode(1.0 / 255.0) as f32; 3];
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        for _ in 0..count {
            in_rgb.push([1.0e-6, 1.04e-6, 1.04e-6]);
            out_rgb.push(near_black);
            density.push(1.0);
            flags.push(SampleFlags::NONE);
        }
        header.n = in_rgb.len() as u32;
        image.samples = SampleSet::new(header, in_rgb, out_rgb, density, flags)
            .expect("fixture samples")
            .into();
    }

    fn fixture(black_rows: usize, recipe_black_rows: usize) -> (HierInput, FirmwareId) {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed: SEED,
            images: 1,
            samples_per_image: 80,
            noise_ucs: 0.2,
            clip_k: CLIP_K,
            space: RgbSpace::Srgb,
            ..crate::synth::SynthConfig::default()
        });
        let base = data.images[0].clone();
        let body_id = looklab_body::BodyId::new("synth/body-0").expect("valid body id");
        let schema_id = BodyId::new("synth/body-0").expect("valid schema body id");
        let firmware = |version: &str| {
            FirmwareId::new(schema_id.clone(), ControlEpochId::new(1), version)
                .expect("firmware identity")
        };
        let plain = firmware("1.0");
        let shifted = firmware("1.1");
        let mut shifted_image = base.clone();
        shift_targets(&mut shifted_image, RgbSpace::Srgb);
        if black_rows > 0 {
            append_black_rows(&mut shifted_image, black_rows);
        }
        let mut images = vec![
            HierImage {
                image: base.clone(),
                firmware: plain,
                wb_mode: WbModeClass(0),
            },
            HierImage {
                image: shifted_image,
                firmware: shifted.clone(),
                wb_mode: WbModeClass(0),
            },
        ];
        if recipe_black_rows > 0 {
            let mut recipe = base.clone();
            recipe.intent = ImageIntent::Recipe;
            append_black_rows(&mut recipe, recipe_black_rows);
            images.push(HierImage {
                image: recipe,
                firmware: shifted.clone(),
                wb_mode: WbModeClass(0),
            });
        }
        let family = LookId::new("family-0").expect("family id");
        let target = FamilyTargetId {
            family,
            version: TargetVersion::new(1).expect("positive target version"),
        };
        let realization = RealizationData {
            id: BodyRealizationId {
                body: schema_id.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new("native").expect("native sim"),
            },
            target: target.clone(),
            model: None,
            images,
            warm: None,
        };
        let prior = BodyPrior {
            source: A0Source::Dng,
            a0_a: base.transform,
            a0_d65: base.transform,
        };
        let body = BodyData {
            id: schema_id.clone(),
            transform: InputTransform::prior(body_id, TransformVersion::new(1), prior),
            default_mode: ExposureModeId(0),
            default_wb_mode: WbModeClass(0),
            charts: Vec::new(),
            warm: None,
            realizations: vec![realization],
        };
        let input = HierInput {
            families: vec![FamilyData {
                target,
                mode: FamilyMode::Fit,
                previous_support: None,
            }],
            bodies: vec![body],
        };
        (input, shifted)
    }

    fn published(fit: &HierarchicalFit, id: &FirmwareId) -> [f64; FIRMWARE_PARAMETERS] {
        fit.families
            .iter()
            .flat_map(|family| family.firmware.iter())
            .find(|(candidate, _)| &candidate.firmware == id)
            .map(|(_, offset)| *offset)
            .expect("the shifted firmware is reported")
    }

    struct Fixture {
        input: HierInput,
        shifted: FirmwareId,
        state_indices: Vec<Vec<usize>>,
        groups: Vec<Vec<usize>>,
        gauges: Vec<ComponentGauge>,
        realization_states: Vec<RealizationState>,
        body_states: Vec<BodyState>,
        contributors: Vec<ContributorId>,
        sigma: Vec<f64>,
        firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    }

    fn fixture_parts(black_rows: usize, recipe_black_rows: usize) -> Fixture {
        let (input, shifted) = fixture(black_rows, recipe_black_rows);
        fixture_parts_from(input, shifted)
    }

    fn fixture_parts_from(input: HierInput, shifted: FirmwareId) -> Fixture {
        let state_indices = state_indices(&input.bodies);
        let options = FitOptions::default();
        let groups = components(&input.bodies, &options);
        let gauges: Vec<ComponentGauge> =
            gauge_bindings(&input.bodies, &groups, &[], &[], &options)
                .expect("gauge bindings")
                .iter()
                .map(|binding| binding.gauge.clone())
                .collect();
        let realization_states: Vec<RealizationState> = input
            .bodies
            .iter()
            .flat_map(|body| {
                body.realizations
                    .iter()
                    .map(|realization| RealizationState::initial(realization, CLIP_K))
            })
            .collect();
        let body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
        let contributors = contributors_of(&input.bodies);
        let sigma = initial_sigma(&contributors);
        Fixture {
            input,
            shifted,
            state_indices,
            groups,
            gauges,
            realization_states,
            body_states,
            contributors,
            sigma,
            firmware: BTreeMap::new(),
        }
    }

    #[test]
    fn normal_capture_gradients_do_not_prevent_polish_certification() {
        let (mut input, shifted) = fixture(0, 0);
        let body = &mut input.bodies[0];
        let images = &mut body.realizations[0].images;
        images.push(images[1].clone());
        images.push(images[1].clone());
        let pin = crate::CaptureNuisance {
            id: crate::CaptureId::Image([1; 16]),
            exposure: 0.0,
            wb_log_r: 0.0,
            wb_log_b: 0.0,
            covariance: [[0.0; 3]; 3],
        };
        images[0].image.capture_id = Some(pin.id);
        images[1].image.capture_id = Some(crate::CaptureId::Rerender {
            credential: [2; 16],
            group: [2; 16],
        });
        images[2].image.capture_id = images[1].image.capture_id;
        images[3].image.capture_id = Some(crate::CaptureId::Image([3; 16]));
        let mut options = options();
        options.capture_gauges = vec![
            crate::CaptureGauge::Exposure {
                body: body.id.clone(),
                mode: body.default_mode,
            },
            crate::CaptureGauge::Wb {
                body: body.id.clone(),
                mode: body.default_wb_mode,
            },
        ];
        options.pinned_captures = vec![pin];
        let mut fixture = fixture_parts_from(input, shifted);
        let objective = build_body_objective(
            &fixture.input.bodies[0],
            &fixture.state_indices[0],
            &mut fixture.realization_states,
            &mut fixture.body_states[0],
            &fixture.gauges[0],
            true,
            false,
            &options,
            false,
            false,
            &BTreeMap::new(),
        )
        .unwrap();
        let layout = &objective.blocks[0].layout;
        let n = layout.total;
        let mut pass = BodyPass {
            gradient: vec![0.0; n],
            hessian: vec![0.0; n * n],
            gradient_error: vec![1e-6; n],
            hessian_abs: vec![1.0; n],
            hessian_terms: 1,
            cost: 0.0,
            pairs: Vec::new(),
            infeasible: false,
        };
        for index in 0..n {
            pass.hessian[index * n + index] = 1.0;
        }
        for (slots, value) in layout.image.iter().zip([1000.0, 1500.0, -500.0, 1000.0]) {
            for &slot in slots {
                pass.gradient[slot] = value;
            }
        }
        let floors_shared = vec![1.0; layout.shared_total()];
        let floors_local = [vec![1.0; layout.local_total()]];
        let report = certify_body_pass(
            std::slice::from_ref(&pass),
            std::slice::from_ref(layout),
            &floors_shared,
            &floors_local,
        );
        let bounds = report.bounds.unwrap();
        assert!(bounds.upper.get() <= CONDITIONAL_POLISH_NATS, "{report:?}");
        let error = 1.0 / 1_048_576.0;
        assert!(bounds.upper.get() >= 1.5 * error * error);
        // The remaining tangent component is three binary-exact values of magnitude 1/8.
        pass.gradient[layout.image[1][1]] += 0.125;
        pass.gradient[layout.image[2][1]] += 0.125;
        pass.gradient[layout.image[3][1]] -= 0.125;
        let report = certify_body_pass(
            &[pass],
            std::slice::from_ref(layout),
            &floors_shared,
            &floors_local,
        );
        let exact_decrement = 3.0 / 128.0;
        let bounds = report.bounds.unwrap();
        assert!(bounds.lower.get() <= exact_decrement);
        assert!(bounds.upper.get() >= exact_decrement);
        let perturbed = 0.125 + error;
        let exact_decrement = 1.5 * perturbed * perturbed;
        assert!(bounds.upper.get() >= exact_decrement);

        fixture.input.families[0].mode =
            FamilyMode::Pinned(Box::new(Look::colorimetric_spline().unwrap()));
        options.fit.max_sweeps = 32;
        options.pinned_sigma = fixture
            .contributors
            .iter()
            .copied()
            .zip(fixture.sigma)
            .collect();
        let fit = fit_realizations(&fixture.input, &options).unwrap();
        assert!(fit.numerically_publishable(), "{:?}", fit.diagnostics);
        let images = &fit.realizations[0].images;
        let values = |image: &ImageNuisances| [image.exposure, image.wb_log_r, image.wb_log_b];
        assert!(values(&images[0]).iter().all(|value| value.abs() < 1e-10));
        for (left, right) in values(&images[1]).into_iter().zip(values(&images[2])) {
            assert!((left - right).abs() < 1e-10);
        }
        for ((left, right), other) in values(&images[1])
            .into_iter()
            .zip(values(&images[2]))
            .zip(values(&images[3]))
            .skip(1)
        {
            assert!((0.5 * (left + right) + other).abs() < 1e-10);
        }
    }

    fn family_pool_of<'a>(fixture: &'a Fixture, include_recipe: bool) -> FamilyPool<'a> {
        let family = &fixture.input.families[0].target.family;
        family_pool(
            family,
            None,
            &fixture.input.bodies,
            &fixture.state_indices,
            &fixture.body_states,
            &fixture.realization_states,
            include_recipe,
            false,
            None,
            &BTreeMap::new(),
            &FitOptions::default(),
        )
    }

    fn look_map(fixture: &Fixture, look: Look) -> BTreeMap<LookId, Look> {
        fixture
            .input
            .families
            .iter()
            .map(|family| (family.target.family.clone(), look.clone()))
            .collect()
    }

    fn trial<'a>(
        fixture: &'a Fixture,
        looks: &'a BTreeMap<LookId, Look>,
        options: &'a HierOptions,
    ) -> TrialContext<'a> {
        TrialContext {
            input: &fixture.input,
            state_indices: &fixture.state_indices,
            realization_states: &fixture.realization_states,
            groups: &fixture.groups,
            gauges: &fixture.gauges,
            firmware: &fixture.firmware,
            look_map: looks,
            contributors: &fixture.contributors,
            sigma: &fixture.sigma,
            stage: FitStage::Native,
            options,
        }
    }

    #[test]
    fn pinned_family_capture_coordinates_survive_the_body_handoff() {
        let (mut input, shifted) = fixture(0, 0);
        let pin = crate::CaptureNuisance {
            id: crate::CaptureId::Image([1; 16]),
            exposure: 0.07,
            wb_log_r: 0.02,
            wb_log_b: -0.01,
            covariance: [[0.0; 3]; 3],
        };
        let images = &mut input.bodies[0].realizations[0].images;
        let mut unpinned = images[1].clone();
        unpinned.image.capture_id = Some(crate::CaptureId::Image([2; 16]));
        images.push(unpinned);
        images[0].image.capture_id = Some(pin.id);
        images[1].image.capture_id = Some(pin.id);
        images[1].image.exposure_mode = ExposureModeId(1);
        let mut fixture = fixture_parts_from(input, shifted);
        fixture.body_states[0].xi = vec![(ExposureModeId(0), 0.08), (ExposureModeId(1), -0.06)];
        fixture.body_states[0].omega = vec![(WbModeClass(0), [0.01, -0.02])];
        for nuisance in &mut fixture.realization_states[0].nuisances[..2] {
            *nuisance = [pin.exposure, pin.wb_log_r, pin.wb_log_b];
        }
        let mut options = options();
        options.fit.max_sweeps = 1;
        options.pinned_captures = vec![pin];
        options.body_pin = BodyPin::Native(vec![BodyResume {
            id: fixture.input.bodies[0].id.clone(),
            state: fixture.body_states[0].to_warm(),
        }]);
        let stage = FamilyStage {
            input: &fixture.input,
            state_indices: &fixture.state_indices,
            groups: &fixture.groups,
            gauges: &fixture.gauges,
            body_states: &fixture.body_states,
            realization_states: &fixture.realization_states,
            firmware: &fixture.firmware,
            contributors: &fixture.contributors,
            sigma: &fixture.sigma,
            options: &options,
        };
        let family = &fixture.input.families[0];
        let mut remaining = options.fit.sweep_budget;
        let solve = stage
            .solve_look(family, None, None, None, None, &mut remaining)
            .expect("family Look solve")
            .expect("native sample pool");
        let FamilySolve {
            result,
            layout,
            origins,
            deferred,
        } = solve;
        drop(deferred);
        apply_family_theta(
            &result.theta,
            &layout,
            &origins,
            &mut fixture.realization_states,
        );
        for (index, offset) in [0.08, -0.06].into_iter().enumerate() {
            let range = layout.image(index);
            let expected = [pin.exposure + offset, pin.wb_log_r, pin.wb_log_b];
            for (actual, expected) in result.theta[range].iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-12);
            }
        }
        let predictions = |fixture: &Fixture| {
            let pool = family_pool_of(fixture, false);
            let problem = Problem::new_with_rows(&pool.images, &pool.rows, &options.fit).unwrap();
            let params = fit::seed_look_only_params(
                &problem,
                &options.fit,
                Some(&result.look),
                CLIP_K,
                &pool.rows,
                Some(&result.theta),
                Some(&pool_nuisances(&pool, &fixture.realization_states)),
                &sigma_pairs(&fixture.contributors, &fixture.sigma),
            )
            .unwrap();
            problem
                .samples
                .iter()
                .map(|sample| {
                    let context = problem.image_ctx(&params, sample.image as usize);
                    let (prediction, _, _) = crate::predict::predict_only(
                        &result.look,
                        &context,
                        sample.rgb,
                        CLIP_K,
                        &sample.target,
                    )
                    .expect("feasible handoff");
                    [prediction.j, prediction.a, prediction.b]
                })
                .collect::<Vec<_>>()
        };
        let before = predictions(&fixture);
        let looks = look_map(&fixture, result.look.clone());
        let run_handoff = |fixture: &mut Fixture| {
            fit_body(
                &fixture.input.bodies[0],
                &fixture.state_indices[0],
                &mut fixture.realization_states,
                &mut fixture.body_states[0],
                &looks,
                &fixture.firmware,
                &fixture.gauges[0],
                true,
                false,
                &fixture.sigma,
                &fixture.contributors,
                &options,
                false,
                BodyHandoff::Preserve,
                &mut 0.0,
                None,
                &BTreeMap::new(),
            )
        };
        let outcome = run_handoff(&mut fixture).expect("body handoff");
        assert_eq!(outcome.status, BodyStatus::WorkLimit);
        let after = predictions(&fixture);
        assert!(!before.is_empty());
        assert_eq!(before.len(), after.len());
        for (before, after) in before.iter().zip(after) {
            for (before, after) in before.iter().zip(after) {
                assert!((before - after).abs() < 1e-10, "{before} vs {after}");
            }
        }
        fixture.realization_states[0].nuisances[0][0] += 0.01;
        assert!(matches!(
            run_handoff(&mut fixture),
            Err(FitError::Hierarchy(_))
        ));
    }

    #[test]
    fn a_firmware_offset_inside_the_domain_is_accepted() {
        let (input, shifted) = fixture(0, 0);
        let fit = fit_hierarchical(&input, &options()).expect("the component fit completes");
        let plain = &input.bodies[0].realizations[0].images[0].firmware;
        let offset = published(&fit, &shifted)[0];
        let contrast = offset - published(&fit, plain)[0];
        assert!(
            contrast < -0.005,
            "the estimated firmware contrast must be kept, got {contrast}"
        );
        assert!(
            (contrast - TONE_SHIFT).abs() <= 0.05,
            "firmware tone contrast {contrast} versus {TONE_SHIFT}"
        );
        assert_eq!(published(&fit, plain), [0.0; FIRMWARE_PARAMETERS]);
    }

    fn displaced_single_body_certificate(pin_body: bool) -> StationarityReport {
        let mut fixture = fixture_parts(0, 0);
        let mut options = options();
        options.fit.n_eff = 1e-9;
        fixture.body_states[0].delta = Delta6::new([0.08, 0.0, 0.0, 0.0, 0.0, 0.0]).unwrap();
        fixture.realization_states[0].clip = options.fit.clip_prior.0;
        for tag in &mut fixture.input.bodies[0].realizations[0].images {
            tag.image.exposure_hint = 0.0;
        }
        if pin_body {
            options.body_pin = BodyPin::Published(vec![BodyResume {
                id: fixture.input.bodies[0].id.clone(),
                state: fixture.body_states[0].to_warm(),
            }]);
        }
        let looks = look_map(&fixture, Look::colorimetric_spline().unwrap());
        let mut remaining = f64::MAX;
        certify_bodies(
            &fixture.input,
            &fixture.state_indices,
            &fixture.body_states,
            &fixture.realization_states,
            &looks,
            &fixture.firmware,
            &fixture.groups,
            &fixture.gauges,
            &[true],
            &fixture.sigma,
            &fixture.contributors,
            &options,
            false,
            &mut remaining,
            &BTreeMap::new(),
        )
    }

    #[test]
    fn a_free_single_body_certificate_includes_the_delta_prior() {
        let report = displaced_single_body_certificate(false);
        assert!(
            matches!(
                report.certificate,
                StationarityCertificate::CertifiedNonstationary { lower } if lower.get() > 63.9
            ),
            "{report:?}"
        );
    }

    #[test]
    fn a_pinned_single_body_certificate_excludes_delta() {
        let report = displaced_single_body_certificate(true);
        assert!(report.certificate.is_certified_stationary(), "{report:?}");
    }

    #[test]
    fn a_one_body_component_certifies_with_the_soft_delta_gauge() {
        let options = options();
        let mut fixture = fixture_parts(0, 0);
        let look = Look::colorimetric_spline().expect("colorimetric spline");
        let looks = look_map(&fixture, look.clone());
        fixture.body_states[0].delta =
            Delta6::new([0.01, -0.02, 0.03, -0.04, 0.05, -0.06]).expect("delta");
        apply_component_gauge(&mut fixture.body_states, &[0], &fixture.input.bodies, false);
        let initial_delta = fixture.body_states[0].delta.params();
        let mut remaining = f64::MAX;
        for _ in 0..32 {
            let gauge_term = delta_gauge_term(
                &fixture.input.bodies,
                &[0],
                0,
                &fixture.body_states,
                &fixture.gauges[0],
            );
            let outcome = fit_body(
                &fixture.input.bodies[0],
                &fixture.state_indices[0],
                &mut fixture.realization_states,
                &mut fixture.body_states[0],
                &looks,
                &fixture.firmware,
                &fixture.gauges[0],
                true,
                true,
                &fixture.sigma,
                &fixture.contributors,
                &options,
                false,
                BodyHandoff::Project,
                &mut remaining,
                gauge_term.as_ref(),
                &BTreeMap::new(),
            )
            .expect("body fit");
            if outcome
                .decrement
                .is_some_and(|value| value <= fit::STATIONARY_DECREMENT_NATS)
            {
                break;
            }
        }
        let report = certify_bodies(
            &fixture.input,
            &fixture.state_indices,
            &fixture.body_states,
            &fixture.realization_states,
            &looks,
            &fixture.firmware,
            &fixture.groups,
            &fixture.gauges,
            &[true],
            &fixture.sigma,
            &fixture.contributors,
            &options,
            false,
            &mut remaining,
            &BTreeMap::new(),
        );
        assert!(
            report.certificate.is_certified_stationary(),
            "the gauge-constrained body certificate is not stationary: {:?}",
            report.certificate
        );
        assert_ne!(fixture.body_states[0].delta.params(), initial_delta);
    }

    #[test]
    fn a_clip_held_on_its_lower_bound_certifies_the_body() {
        let mut options = options();
        options.fit.clip_prior = (0.0, 0.0005);
        let mut fixture = fixture_parts(0, 0);
        options.body_pin = BodyPin::Native(vec![BodyResume {
            id: fixture.input.bodies[0].id.clone(),
            state: fixture.body_states[0].to_warm(),
        }]);
        let looks = look_map(
            &fixture,
            Look::colorimetric_spline().expect("colorimetric spline"),
        );
        let mut remaining = f64::MAX;
        for _ in 0..32 {
            let outcome = fit_body(
                &fixture.input.bodies[0],
                &fixture.state_indices[0],
                &mut fixture.realization_states,
                &mut fixture.body_states[0],
                &looks,
                &fixture.firmware,
                &fixture.gauges[0],
                true,
                false,
                &fixture.sigma,
                &fixture.contributors,
                &options,
                false,
                BodyHandoff::Project,
                &mut remaining,
                None,
                &BTreeMap::new(),
            )
            .expect("body fit");
            if outcome
                .decrement
                .is_some_and(|value| value <= fit::STATIONARY_DECREMENT_NATS)
            {
                break;
            }
        }
        let clips: Vec<f64> = fixture
            .realization_states
            .iter()
            .map(|state| state.clip)
            .collect();
        assert!(
            clips.iter().all(|clip| *clip == CLIP_K_MIN),
            "the clip prior must hold every clip on its lower bound: {clips:?}"
        );
        let report = certify_bodies(
            &fixture.input,
            &fixture.state_indices,
            &fixture.body_states,
            &fixture.realization_states,
            &looks,
            &fixture.firmware,
            &fixture.groups,
            &fixture.gauges,
            &[true],
            &fixture.sigma,
            &fixture.contributors,
            &options,
            false,
            &mut remaining,
            &BTreeMap::new(),
        );
        assert!(
            report.certificate.is_certified_stationary(),
            "a body whose clip is held on its bound is not stationary: {:?}",
            report.certificate
        );
    }

    #[test]
    fn a_one_body_keeps_non_gauge_mode_and_wb_priors() {
        let mut options = options();
        options.fit.body_wb_prior_sd = crate::BodyWbPriorSd(0.04);
        let mut fixture = fixture_parts(0, 0);
        let image = &mut fixture.input.bodies[0].realizations[0].images[0];
        image.image.exposure_mode = ExposureModeId(1);
        image.image.nominal_mode_offset = 0.25.try_into().unwrap();
        image.wb_mode = WbModeClass(1);
        fixture.body_states[0].xi = vec![(ExposureModeId(1), 0.5)];
        fixture.body_states[0].omega = vec![(WbModeClass(1), [0.3, -0.2])];
        let look = Look::colorimetric_spline().expect("colorimetric spline");
        let looks = look_map(&fixture, look);
        let precision = fixture.input.bodies[0]
            .transform
            .covariance()
            .precision()
            .expect("delta precision");
        let mut states = fixture.realization_states.clone();
        let mut body_state = fixture.body_states[0].clone();
        let objective = build_body_objective(
            &fixture.input.bodies[0],
            &fixture.state_indices[0],
            &mut states,
            &mut body_state,
            &fixture.gauges[0],
            true,
            false,
            &options,
            false,
            false,
            &BTreeMap::new(),
        )
        .expect("one-body objective");
        let passes = body_pass_objective(
            &objective,
            &fixture.input.bodies[0],
            &body_state,
            |index| &states[index],
            &looks,
            &fixture.firmware,
            &fixture.sigma,
            &fixture.contributors,
            &options,
            &precision,
            false,
            None,
        )
        .expect("one-body pass");
        let layouts: Vec<BodyLayout> = objective
            .blocks
            .iter()
            .map(|block| block.layout.clone())
            .collect();
        let without_priors = body_pass_objective(
            &objective,
            &fixture.input.bodies[0],
            &body_state,
            |index| &states[index],
            &looks,
            &fixture.firmware,
            &fixture.sigma,
            &fixture.contributors,
            &options,
            &precision,
            true,
            None,
        )
        .expect("one-body pass without priors");
        let mode_sd = options.fit.exposure_mode_prior_sd;
        let wb_sd = options.fit.body_wb_prior_sd.0;
        let prior =
            0.5 * (0.25 * 0.25 / (mode_sd * mode_sd) + (0.3 * 0.3 + 0.2 * 0.2) / (wb_sd * wb_sd));
        assert!(
            (passes[0].cost - without_priors[0].cost - prior).abs() < 1e-6,
            "the exposure-mode and WB-class priors are missing from the cost"
        );
        let (floors_shared, floors_local) = body_floors(&objective, &precision, &options, None);
        let report = certify_body_pass(&passes, &layouts, &floors_shared, &floors_local);
        assert!(
            matches!(
                report.certificate,
                StationarityCertificate::CertifiedNonstationary { .. }
            ),
            "a non-stationary one-body state was certified: {:?}",
            report.certificate
        );
    }

    #[test]
    fn the_firmware_trial_rejects_an_offset_outside_the_domain() {
        let fixture = fixture_parts(24, 0);
        let pool = family_pool_of(&fixture, false);
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let scales = sigma_pairs(&fixture.contributors, &fixture.sigma);
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        assert!(
            firmware_offset_feasible(
                &base,
                &pool.images,
                &pool.rows,
                &pool.firmware,
                &fixture.input.bodies[0].realizations[0].firmware_key(&fixture.shifted),
                [0.0; FIRMWARE_PARAMETERS],
                CLIP_K,
                &options().fit,
                &scales,
                &mut remaining,
                &mut evaluations,
            )
            .expect("feasibility check"),
            "the current offset is feasible"
        );
        assert!(
            !firmware_offset_feasible(
                &base,
                &pool.images,
                &pool.rows,
                &pool.firmware,
                &fixture.input.bodies[0].realizations[0].firmware_key(&fixture.shifted),
                [-0.5, 0.0],
                CLIP_K,
                &options().fit,
                &scales,
                &mut remaining,
                &mut evaluations,
            )
            .expect("feasibility check"),
            "an offset below the lightness wall must be rejected"
        );
    }

    /// Set the designated exposure coordinate to `c` and compensate the per-image exposure
    /// nuisance so the pool hint, and therefore the entry state, is unchanged.
    fn exposure_compensated(fixture: &mut Fixture, c: f64) {
        for (component, members) in fixture.groups.iter().enumerate() {
            let gauge = &fixture.gauges[component];
            for index in members {
                fixture.body_states[*index]
                    .xi
                    .push((gauge.exposure_mode, c));
            }
        }
        for state in &mut fixture.realization_states {
            for nuisance in &mut state.nuisances {
                nuisance[0] = -c;
            }
        }
    }

    /// The colorimetric tone raised at its top coefficient: unchanged below the
    /// top exposure knot and past the inverse lightness limit at the saturated
    /// highlight end.
    fn lifted_tone(base: &Look, lift: f64) -> Look {
        let mut out = base.clone();
        if let Tone::Spline { c0, beta } = base.tone {
            let mut beta = beta;
            beta[TONE_COEFS - 1] += lift;
            out.tone = Tone::spline(c0, beta).expect("lifted tone");
        }
        out
    }

    #[test]
    fn a_pin_that_leaves_the_domain_is_rejected() {
        let options = options();
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let lifted = lifted_tone(&base, 20.0);
        let mut found = false;
        for c in [-8.0, -6.0, -4.0, 8.0, 6.0, 4.0] {
            let mut fixture = fixture_parts(24, 0);
            exposure_compensated(&mut fixture, c);
            let looks = look_map(&fixture, lifted.clone());
            let mut remaining = f64::MAX;
            let mut evaluations = 0usize;
            {
                let trial = trial(&fixture, &looks, &options);
                let mut work = TrialWork {
                    remaining: &mut remaining,
                    evaluations: &mut evaluations,
                };
                if !trial
                    .states_feasible(&fixture.body_states, &fixture.groups[0], &mut work)
                    .expect("entry state")
                {
                    continue;
                }
            }
            let mut rejected = fixture.body_states.clone();
            let pinned = {
                let trial = trial(&fixture, &looks, &options);
                let mut work = TrialWork {
                    remaining: &mut remaining,
                    evaluations: &mut evaluations,
                };
                trial
                    .apply_pins(&mut rejected, &mut work)
                    .expect("pin trial")
            };
            if !pinned {
                assert_eq!(
                    rejected[0]
                        .xi
                        .iter()
                        .find(|(mode, _)| *mode == fixture.gauges[0].exposure_mode),
                    Some(&(fixture.gauges[0].exposure_mode, c)),
                    "the rejected pin is not committed"
                );
                found = true;
                break;
            }
        }
        assert!(found, "no exposure pin on this fixture leaves the domain");
        // The pin used to be rejected by the deep clip shoulder. That state is a
        // feasible output-neutral crossing now, so the same pin is kept.
        let mut fixture = fixture_parts(24, 0);
        exposure_compensated(&mut fixture, -8.0);
        let looks = look_map(&fixture, base);
        let mut accepted = fixture.body_states.clone();
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        let pinned = {
            let trial = trial(&fixture, &looks, &options);
            let mut work = TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            };
            trial
                .apply_pins(&mut accepted, &mut work)
                .expect("pin trial")
        };
        assert!(pinned, "the deep clip shoulder must stay feasible");
    }

    #[test]
    fn a_pin_that_stays_inside_the_domain_is_kept() {
        let mut fixture = fixture_parts(24, 0);
        exposure_compensated(&mut fixture, 0.1);
        let options = options();
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let looks = look_map(&fixture, base);
        let mut accepted = fixture.body_states.clone();
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        let pinned = {
            let trial = trial(&fixture, &looks, &options);
            let mut work = TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            };
            trial
                .apply_pins(&mut accepted, &mut work)
                .expect("pin trial")
        };
        assert!(pinned, "the pin inside the domain is applied");
        assert_eq!(
            accepted[0]
                .xi
                .iter()
                .find(|(mode, _)| *mode == fixture.gauges[0].exposure_mode),
            Some(&(fixture.gauges[0].exposure_mode, 0.0)),
            "the accepted pin zeroes the reference coordinate"
        );
    }

    #[test]
    fn a_recentre_that_leaves_the_domain_is_rejected() {
        let mut fixture = fixture_parts(24, 0);
        let delta = Delta6::new([0.01, 0.0, 0.0, 0.0, 0.0, 0.0]).expect("delta");
        fixture.body_states[0].delta = delta;
        let options = options();
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let feasible_looks = look_map(&fixture, base.clone());
        let mut accepted = fixture.body_states.clone();
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        let recentred = {
            let trial = trial(&fixture, &feasible_looks, &options);
            let mut work = TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            };
            trial
                .apply_recentre(&mut accepted, 0, false, &mut work)
                .expect("recentre trial")
        };
        assert!(recentred, "the recentre inside the domain is applied");
        assert_eq!(
            accepted[0].delta,
            Delta6::ZERO,
            "the accepted recentre is committed"
        );
        let infeasible_looks = look_map(&fixture, firmware_look(&base, [-0.5, 0.0]));
        let mut rejected = fixture.body_states.clone();
        let rejected_recentre = {
            let trial = trial(&fixture, &infeasible_looks, &options);
            let mut work = TrialWork {
                remaining: &mut remaining,
                evaluations: &mut evaluations,
            };
            trial
                .apply_recentre(&mut rejected, 0, false, &mut work)
                .expect("recentre trial")
        };
        assert!(
            !rejected_recentre,
            "the recentre that leaves the domain is rejected"
        );
        assert_eq!(
            rejected[0].delta, delta,
            "the rejected recentre is not committed"
        );
    }

    #[test]
    fn the_estimator_rows_follow_the_authoritative_eligibility() {
        let mut fixture = fixture_parts(0, 0);
        fixture.body_states[0].delta = Delta6::new([0.5, 0.5, 0.5, 0.5, 0.5, 0.5]).expect("delta");
        let mode = fixture.input.bodies[0].realizations[0].images[0]
            .image
            .exposure_mode;
        fixture.body_states[0].xi.push((mode, 8.0));
        let pool = family_pool_of(&fixture, false);
        let options = options().fit;
        let modified = Problem::new_with(&pool.images, None, &options).expect("modified rows");
        let authoritative =
            Problem::new_with_rows(&pool.images, &pool.rows, &options).expect("authoritative rows");
        eprintln!(
            "firmware estimator rows modified {} excluded {} authoritative {} excluded {}",
            modified.samples.len(),
            modified.excluded_samples,
            authoritative.samples.len(),
            authoritative.excluded_samples
        );
        assert!(
            modified.samples.len() != authoritative.samples.len()
                || modified.excluded_samples != authoritative.excluded_samples,
            "the fixture must distinguish the two eligibility probes"
        );
    }

    #[test]
    fn pinned_look_excludes_a_row_just_outside_the_domain() {
        let (mut input, _) = fixture(1, 0);
        let body = &mut input.bodies[0];
        let realization = &mut body.realizations[0];
        realization.images.remove(0);
        let image = &realization.images[0].image;
        let mut look = Look::colorimetric_spline().expect("colorimetric spline");
        let rgb = image.samples.in_rgb().last().unwrap().map(f64::from);
        let xyz = looklab_color::Xyz::from_array(image.transform.mul_vec(rgb));
        let values = look.layer_values(&looklab_model::LookInput::new(xyz));
        let Tone::Spline { c0, beta } = look.tone else {
            unreachable!()
        };
        look.tone = Tone::spline(c0 - values.t - 1e-6, beta).expect("pinned tone");
        input.families[0].mode = FamilyMode::Pinned(Box::new(look));
        let mut options = options();
        options.body_pin = BodyPin::Native(vec![BodyResume {
            id: body.id.clone(),
            state: BodyState::initial(body).to_warm(),
        }]);
        options.fit.max_sweeps = 20;
        let fit = fit_realizations(&input, &options).expect("pinned Look fit");
        assert_eq!(
            fit.diagnostics.sample_exclusions,
            vec![SampleExclusion {
                reason: crate::SampleExclusionReason::PinnedLookDomain,
                samples: 1,
            }]
        );
        assert_eq!(
            fit.realizations[0].sample_counts,
            looklab_schema::FitSampleCounts::pinned_look_domain(80, 1)
        );
        assert!(
            fit.numerically_publishable(),
            "{:?}",
            fit.diagnostics.limitations
        );
        let checkpoint = serde_json::to_vec(&fit.state).expect("checkpoint");
        options.resume = Some(serde_json::from_slice(&checkpoint).expect("resume"));
        let resumed = fit_realizations(&input, &options).expect("resume pinned Look fit");
        assert_eq!(
            resumed.diagnostics.sample_exclusions,
            fit.diagnostics.sample_exclusions
        );
        assert_eq!(
            resumed.realizations[0].sample_counts,
            fit.realizations[0].sample_counts
        );
    }

    #[test]
    fn pinned_look_counts_no_rows_used_when_only_zero_weight_rows_remain() {
        let (mut input, _) = fixture(1, 0);
        let body = &mut input.bodies[0];
        let image = &mut body.realizations[0].images[1].image;
        let mut weights = vec![0.0; image.samples.n()];
        *weights.last_mut().unwrap() = 1.0;
        image.sample_trust = Some(weights.into());
        let mut look = Look::colorimetric_spline().expect("colorimetric spline");
        let rgb = image.samples.in_rgb().last().unwrap().map(f64::from);
        let xyz = looklab_color::Xyz::from_array(image.transform.mul_vec(rgb));
        let values = look.layer_values(&looklab_model::LookInput::new(xyz));
        let Tone::Spline { c0, beta } = look.tone else {
            unreachable!()
        };
        look.tone = Tone::spline(c0 - values.t - 1e-6, beta).expect("pinned tone");
        input.families[0].mode = FamilyMode::Pinned(Box::new(look));
        let mut options = options();
        options.body_pin = BodyPin::Native(vec![BodyResume {
            id: body.id.clone(),
            state: BodyState::initial(body).to_warm(),
        }]);
        options.fit.max_sweeps = 20;
        let fit = fit_realizations(&input, &options).expect("pinned Look fit");
        assert_eq!(
            fit.realizations[0].sample_counts,
            looklab_schema::FitSampleCounts::pinned_look_domain(80, 1)
        );
        let records = &fit.realizations[0].capture_eligibility;
        assert_eq!(records[1].used, 0);
        assert_eq!(records[1].excluded.samples, 1);
        assert_eq!(records[1].unusable, None);
        options.resume =
            Some(serde_json::from_slice(&serde_json::to_vec(&fit.state).unwrap()).unwrap());
        let resumed = fit_realizations(&input, &options).expect("resume pinned Look fit");
        assert_eq!(resumed.realizations[0].capture_eligibility, *records);
        assert_eq!(
            resumed.realizations[0].sample_counts,
            fit.realizations[0].sample_counts
        );
    }
}
