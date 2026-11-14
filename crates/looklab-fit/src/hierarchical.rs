// SPDX-License-Identifier: AGPL-3.0-or-later
//! Global hierarchical fit across bodies (docs/02 §4.3): block coordinate descent
//! between body/realization parameters and the shared family target, then a recipe
//! stage with the family target frozen.

use std::collections::{BTreeMap, BTreeSet};

use looklab_body::{
    A0Source, AnchorOptions, Delta6, InputTransform, TransformVersion, chart_anchor_terms,
};
use looklab_color::{Mat3, RgbSpace};
use looklab_model::basis::TONE_COEFS;
use looklab_model::domain_penalty::{DOMAIN_AXES, PenaltyDerivatives};
use looklab_model::realization::{ControlResponseModel, Delta, ResponseComponent};
use looklab_model::{Look, Tone};
use looklab_schema::{
    BodyId, BodyRealizationId, ControlEpochId, FamilyTargetId, FirmwareVersion, LookId,
};

use crate::fit;
use crate::gauge::{ComponentGauge, WbModeClass};
use crate::layout::{Layout, Params, softplus_inverse, softplus_slope};
use crate::predict::{ColumnMap, ImageCtx, Jac, ResponseTerm, evaluate_sample};
use crate::problem::{Problem, RowModel, Sample};
use crate::solve::{factor_in_place, solve_in_place};
use crate::types::{
    CertificateOrigin, CertificateTermination, CertificateWork, ContributorId, Density,
    ExposureModeId, ExposureOffset, FinalStageState, FitError, FitImage, FitOptions, FitStage,
    ImageIntent, ImageNuisances, Nats, PreviousSupport, ProbeUncertainty, Result, StageLambdas,
    StationarityBounds, StationarityCertificate, StationarityReport,
};

mod component;

/// Two firmware offset coordinates: a constant `T` shift and a constant `log G` shift.
pub const FIRMWARE_PARAMETERS: usize = 2;

const RESPONSE_PRIOR_PRECISION: f64 = 10.0;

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
    pub firmware: FirmwareId,
}

#[derive(Clone, Debug)]
pub struct HierImage {
    pub image: FitImage,
    pub firmware: FirmwareId,
    pub wb_mode: WbModeClass,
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

#[derive(Clone, Debug)]
pub struct RealizationData {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub model: Option<ControlResponseModel>,
    pub images: Vec<HierImage>,
    pub warm: Option<RealizationWarmStart>,
}

#[derive(Clone, Debug)]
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
    /// Chart- and SSF-sourced priors are tight enough to define the global `Δ` gauge.
    pub fn anchored(&self) -> bool {
        matches!(self.transform.source(), A0Source::Ssf | A0Source::Chart)
    }

    fn native_samples(&self) -> usize {
        self.realizations
            .iter()
            .flat_map(|realization| realization.images.iter())
            .filter(|image| image.image.intent == ImageIntent::Native)
            .map(|image| image.image.samples.n())
            .sum()
    }
}

#[derive(Clone, Debug)]
pub enum FamilyMode {
    Fit { initial: Option<Look> },
    Pinned(Look),
}

#[derive(Clone, Debug)]
pub struct FamilyData {
    pub target: FamilyTargetId,
    pub mode: FamilyMode,
    pub previous_support: Option<PreviousSupport>,
}

impl FamilyData {
    pub fn pinned(target: FamilyTargetId, look: Look) -> Self {
        Self {
            target,
            mode: FamilyMode::Pinned(look),
            previous_support: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HierInput {
    pub families: Vec<FamilyData>,
    pub bodies: Vec<BodyData>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HierStateGeneration(pub u32);

impl HierStateGeneration {
    /// Generation 5: the component joint refinement and its soft mean-zero Delta gauge,
    /// with generation 4's family-scoped firmware keys, frozen retained rows, free/fixed
    /// body coordinates, four-wall domain penalty and opaque final-stage state.
    pub const CURRENT: Self = Self(5);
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
    /// Contributor variance per id.
    pub sigma: Vec<(ContributorId, f64)>,
    pub body_decrement: Option<f64>,
    pub families_certified: bool,
    pub converged: bool,
}

#[derive(Clone, Debug, PartialEq)]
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
    /// Initial contributor variances for the free stage and fixed scales for the realization stage.
    pub shared_sigma: Vec<(ContributorId, f64)>,
    /// Firmware offsets in force; the free stage updates them, the pinned stage never does.
    pub firmware: Vec<(FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    /// Whether shared body Δ/ξ/ω are free or fixed at an authoritative body-stage state.
    pub body_pin: BodyPin,
    pub resume: Option<HierState>,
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
            shared_sigma: Vec::new(),
            firmware: Vec::new(),
            body_pin: BodyPin::Free,
            resume: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BodyParameters {
    pub id: BodyId,
    /// Fitted `Δ` with the source prior covariance.
    pub transform: InputTransform,
    pub exposure: Vec<ExposureOffset>,
    pub wb: Vec<(WbModeClass, [f64; 2])>,
}

#[derive(Clone, Debug)]
pub struct RealizationParameters {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    /// Fitted realization clip; distinct from the family's nominal rendering clip.
    pub clip_k: f64,
    pub images: Vec<ImageNuisances>,
    pub model: Option<ControlResponseModel>,
    pub recipe_fitted: bool,
    /// LM damping at the returned state, for subject-bound resume.
    pub damping: f64,
}

#[derive(Clone, Debug)]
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
pub struct BodyGroup {
    pub body: BodyId,
    pub images: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct FamilyParameters {
    pub target: FamilyTargetId,
    pub look: Look,
    pub firmware: Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])>,
    pub probes: ProbeUncertainty,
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
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    /// Family probe uncertainty uses the nominal target clip, not each realization's fitted k.
    NominalClipForProbeUncertainty,
}

#[derive(Clone, Debug)]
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
}

#[derive(Clone, Debug)]
pub struct HierarchicalFit {
    pub families: Vec<FamilyParameters>,
    pub bodies: Vec<BodyParameters>,
    pub realizations: Vec<RealizationParameters>,
    pub components: Vec<ComponentGauge>,
    pub diagnostics: HierDiagnostics,
    pub state: HierState,
}

#[derive(Clone, Debug)]
pub struct PinnedFamily {
    pub target: FamilyTargetId,
    pub look: Look,
}

#[derive(Clone, Debug)]
pub struct GaugeBinding {
    pub gauge: ComponentGauge,
    /// `true` only when the binding came from `HierOptions::gauges`.
    pub persisted: bool,
}

/// Persisted gauge plus the bodies of the component it was established for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GaugeScope {
    pub gauge: ComponentGauge,
    pub bodies: Vec<BodyId>,
}

#[derive(Clone, Debug)]
pub struct RealizationFit {
    pub families: Vec<PinnedFamily>,
    pub bodies: Vec<BodyParameters>,
    pub realizations: Vec<RealizationParameters>,
    pub gauges: Vec<GaugeBinding>,
    pub diagnostics: HierDiagnostics,
    pub state: HierState,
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
                .body_certificate
                .is_some_and(|report| report.certificate.is_certified_stationary())
            && self
                .diagnostics
                .native_body_certificate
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

#[derive(Clone, Debug)]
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

#[derive(Clone, Debug)]
struct RealizationState {
    clip: f64,
    nuisances: Vec<[f64; 3]>,
    response: Option<ControlResponseModel>,
    coefficients: Vec<f64>,
    damping: f64,
}

impl RealizationState {
    fn initial(realization: &RealizationData, clip: f64) -> Self {
        match &realization.warm {
            Some(warm) => Self::from_warm(warm, realization.images.len()),
            None => Self {
                clip,
                nuisances: vec![[0.0; 3]; realization.images.len()],
                response: realization.model.clone(),
                coefficients: Vec::new(),
                damping: 1e-3,
            },
        }
    }

    fn from_warm(warm: &RealizationWarmStart, images: usize) -> Self {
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
            response: warm.response.clone(),
            coefficients: warm.coefficients.clone(),
            damping: warm.damping,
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
    response: Vec<usize>,
    total: usize,
    offset: usize,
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

struct BodyPass {
    gradient: Vec<f64>,
    hessian: Vec<f64>,
    /// Forward error bound from sample and prior accumulation.
    gradient_error: Vec<f64>,
    /// Absolute row sum of the accumulated Hessian.
    hessian_abs: Vec<f64>,
    /// Sequential operation count used by the Hessian error bound.
    hessian_terms: usize,
    cost: f64,
    pairs: Vec<Vec<(f64, f64)>>,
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
}

struct BodyOutcome {
    pairs: Vec<Vec<(f64, f64)>>,
    evaluations: usize,
    decrement: Option<f64>,
    exhausted: bool,
    plateau: bool,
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
    delta_free: bool,
    fixed: bool,
    response_count: usize,
    offset: usize,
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
                if designated && *mode == gauge.exposure_mode {
                    None
                } else {
                    Some(alloc())
                }
            })
            .collect();
        let omega: Vec<[Option<usize>; 2]> = wb_modes
            .iter()
            .map(|mode| {
                if designated && *mode == gauge.wb_mode {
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
        response,
        total: next,
        offset,
    }
}

fn tone_slopes(look: &Look) -> [f64; TONE_COEFS] {
    let mut slopes = [1.0_f64; TONE_COEFS];
    if let Tone::Spline { beta, .. } = &look.tone {
        for (slope, value) in slopes.iter_mut().zip(beta.iter()) {
            *slope = softplus_slope(softplus_inverse(*value));
        }
    }
    slopes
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
) -> Result<BodyPass> {
    let total = layout.total;
    let mut gradient = vec![0.0_f64; total];
    let mut gradient_abs = vec![0.0_f64; total];
    let mut hessian = vec![0.0_f64; total * total];
    let mut hessian_abs = vec![0.0_f64; total];
    let mut cost = 0.0;
    let mut infeasible = false;
    let mut pairs: Vec<Vec<(f64, f64)>> = vec![Vec::new(); contributors.len()];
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
        slopes: [f64; TONE_COEFS],
        tone_clamp: [crate::predict::ToneClamp; TONE_COEFS],
    }
    let firmware_ids: Vec<FamilyFirmwareId> = active
        .iter()
        .map(|index| FamilyFirmwareId {
            family: realization.target.family.clone(),
            firmware: realization.images[*index].firmware.clone(),
        })
        .collect();
    let active_looks: Vec<ActiveLook> = (0..active.len())
        .map(|position| {
            let base = looks
                .get(&realization.target.family)
                .cloned()
                .unwrap_or_else(Look::colorimetric);
            let offset = firmware
                .get(&firmware_ids[position])
                .copied()
                .unwrap_or([0.0; 2]);
            let mut look = firmware_look(&base, offset);
            let mut delta = Delta::default();
            for term in &terms[position] {
                if let Some(layer) = term.component.layer() {
                    let value = state.coefficients.get(term.index).copied().unwrap_or(0.0);
                    delta.add(layer, term.feature, value * term.phi);
                }
            }
            let tone_clamp = match look.tone.betas() {
                Some(beta)
                    if terms[position].iter().any(|term| {
                        term.component == ResponseComponent::Tone && term.feature > 0
                    }) =>
                {
                    crate::problem::response_tone_clamp(
                        core::array::from_fn(|k| beta[k]),
                        &terms[position],
                        &state.coefficients,
                    )
                }
                _ => [crate::predict::ToneClamp::Interior; TONE_COEFS],
            };
            let slopes = tone_slopes(&look);
            look = delta.apply(&look)?;
            Ok(ActiveLook {
                look,
                slopes,
                tone_clamp,
            })
        })
        .collect::<Result<_>>()?;

    let mut jac = Jac::default();
    for sample in samples {
        let position = sample.image as usize;
        let body_index = active[position];
        let tag = &realization.images[body_index];
        let nuisance = state.nuisances[body_index];
        let mode_position = layout
            .mode_ids
            .iter()
            .position(|mode| *mode == tag.image.exposure_mode)
            .unwrap_or(0);
        let wb_position = layout
            .wb_ids
            .iter()
            .position(|mode| *mode == tag.wb_mode)
            .unwrap_or(0);
        let xi = body_state.xi(tag.image.exposure_mode);
        let omega = body_state.omega(tag.wb_mode);
        let mut log_r = omega[0] + nuisance[1];
        let mut log_b = omega[1] + nuisance[2];
        for term in &terms[position] {
            let value = state.coefficients.get(term.index).copied().unwrap_or(0.0) * term.phi;
            match term.component {
                ResponseComponent::WbR => log_r += value,
                ResponseComponent::WbB => log_b += value,
                _ => {}
            }
        }
        let ActiveLook {
            look,
            slopes,
            tone_clamp,
        } = &active_looks[position];
        let a0 = tag.image.transform;
        let transform = a0.mul(&body_state.delta.transform());
        let context = ImageCtx {
            transform,
            a0,
            space: spaces[position],
            exposure_scale: libm::pow(2.0, xi + nuisance[0]),
            wb_r: libm::exp(log_r),
            wb_b: libm::exp(log_b),
            tone_clamp: *tone_clamp,
        };
        let columns = ColumnMap {
            mode: None,
            image: Some(layout.image[position][0] + layout.offset),
            wb_r: Some(layout.image[position][1] + layout.offset),
            wb_b: Some(layout.image[position][2] + layout.offset),
            clip: None,
            exposure_extra: if layout.fixed {
                None
            } else {
                layout
                    .xi
                    .get(mode_position)
                    .copied()
                    .flatten()
                    .map(|index| index + layout.offset)
            },
            wb_r_extra: if layout.fixed {
                None
            } else {
                layout
                    .omega
                    .get(wb_position)
                    .and_then(|pair| pair[0])
                    .map(|index| index + layout.offset)
            },
            wb_b_extra: if layout.fixed {
                None
            } else {
                layout
                    .omega
                    .get(wb_position)
                    .and_then(|pair| pair[1])
                    .map(|index| index + layout.offset)
            },
            clip_extra: Some(layout.clip + layout.offset),
            delta: layout
                .delta_free
                .then(|| layout.delta.map(|index| index + layout.offset)),
            second: false,
            curvature: false,
            clip_geometry: crate::predict::ClipGeometry::Linear,
        };
        let evaluated = evaluate_sample(
            look,
            problem_layout,
            &context,
            &columns,
            sample.rgb,
            state.clip,
            1.0,
            slopes,
            &terms[position],
            &sample.target,
            &mut jac,
        );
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
        let contributor = contributor_index(contributors, tag.image.contributor);
        let variance = libm::exp(2.0 * sigma[contributor]);
        let nu = options.fit.nu;
        let ratio = squared / (nu * variance);
        let alpha = (nu + 3.0) / (nu * variance + squared);
        let weight = sample.weight;
        cost += weight
            * (0.5 * (nu + 3.0) * libm::log1p(ratio) + 1.5 * libm::log(variance) + penalty.value);
        pairs[contributor].push((weight, squared));
        let contribution = weight * alpha;

        let mut buffer: Vec<(u32, [f64; 3], [f64; DOMAIN_AXES])> =
            Vec::with_capacity(jac.cols.len());
        for (index, (column, derivative)) in jac.cols.iter().zip(jac.derivs.iter()).enumerate() {
            let local = map[*column as usize];
            if local != u32::MAX {
                buffer.push((local, *derivative, evaluated.axis_terms[index]));
            }
        }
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
    }

    let exposure_sd = options.fit.exposure_prior_sd;
    let wb_sd = options.fit.wb_prior_sd;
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
                let value = body_state.xi(*mode);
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
                    gradient[index] += value / (wb_sd * wb_sd);
                    gradient_abs[index] += (value / (wb_sd * wb_sd)).abs();
                    hessian[index * total + index] += 1.0 / (wb_sd * wb_sd);
                    hessian_abs[index] += 1.0 / (wb_sd * wb_sd);
                    cost += 0.5 * value * value / (wb_sd * wb_sd);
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
        let delta = nuisance[0] - hint;
        gradient[columns[0]] += delta / (exposure_sd * exposure_sd);
        gradient_abs[columns[0]] += (delta / (exposure_sd * exposure_sd)).abs();
        hessian[columns[0] * total + columns[0]] += 1.0 / (exposure_sd * exposure_sd);
        hessian_abs[columns[0]] += 1.0 / (exposure_sd * exposure_sd);
        cost += 0.5 * delta * delta / (exposure_sd * exposure_sd);
        for channel in 0..2 {
            let value = nuisance[1 + channel];
            gradient[columns[1 + channel]] += value / (wb_sd * wb_sd);
            gradient_abs[columns[1 + channel]] += (value / (wb_sd * wb_sd)).abs();
            hessian[columns[1 + channel] * total + columns[1 + channel]] += 1.0 / (wb_sd * wb_sd);
            hessian_abs[columns[1 + channel]] += 1.0 / (wb_sd * wb_sd);
            cost += 0.5 * value * value / (wb_sd * wb_sd);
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

    let terms = samples
        .len()
        .saturating_mul(total + 1)
        .saturating_add(total + 1);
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
    indices
}

#[allow(clippy::too_many_arguments)]
fn solve_body_step(passes: &[BodyPass], layouts: &[BodyLayout], damping: f64) -> Option<JointStep> {
    let s = layouts.first().map_or(0, BodyLayout::shared_total);
    if layouts.iter().any(|layout| layout.shared_total() != s) {
        return None;
    }
    let mut a = vec![0.0_f64; s * s];
    let mut rhs = vec![0.0_f64; s];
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
            rhs[i] -= pass.gradient[i];
            for j in 0..s {
                a[i * s + j] += pass.hessian[i * n + j];
            }
        }
        let mut local = vec![0.0_f64; l];
        local.copy_from_slice(&pass.gradient[s..]);
        solve_in_place(&b, l, &mut local);
        for i in 0..s {
            let mut value = 0.0;
            for k in 0..l {
                value += pass.hessian[i * n + s + k] * local[k];
            }
            rhs[i] += value;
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
    let mut shared = rhs;
    if s > 0 {
        if !factor_in_place(&mut a, s) {
            return None;
        }
        solve_in_place(&a, s, &mut shared);
    }
    let mut locals = Vec::with_capacity(factored.len());
    for (pass, layout, b) in &factored {
        let l = layout.local_total();
        let n = layout.total;
        let mut local = vec![0.0_f64; l];
        local.copy_from_slice(&pass.gradient[s..]);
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
    Some(JointStep { shared, locals })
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
            state.coefficients[position] += factor * step[*local - base];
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

/// The designated body's default exposure mode and WB class are the component reference.
/// Returns whether a coordinate moved.
fn enforce_body_gauge(state: &mut BodyState, gauge: &ComponentGauge, designated: bool) -> bool {
    if !designated {
        return false;
    }
    let mut changed = false;
    if let Some((_, value)) = state
        .xi
        .iter_mut()
        .find(|(candidate, _)| *candidate == gauge.exposure_mode)
    {
        changed |= *value != 0.0;
        *value = 0.0;
    }
    if let Some((_, value)) = state
        .omega
        .iter_mut()
        .find(|(candidate, _)| *candidate == gauge.wb_mode)
    {
        changed |= *value != [0.0; 2];
        *value = [0.0; 2];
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
) -> Result<BodyObjective> {
    let actives: Vec<Vec<usize>> = body
        .realizations
        .iter()
        .map(|realization| {
            realization
                .images
                .iter()
                .enumerate()
                .filter(|(_, tag)| include_recipe || tag.image.intent == ImageIntent::Native)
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
            if !modes.contains(&mode) {
                modes.push(mode);
            }
            let wb = realization.images[*index].wb_mode;
            if !wb_modes.contains(&wb) {
                wb_modes.push(wb);
            }
        }
    }
    let mut blocks = Vec::new();
    let mut sample_cost = 0.0;
    let stage = if include_recipe {
        FitStage::Published
    } else {
        FitStage::Native
    };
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
                let mut image = realization.images[*index].image.clone();
                if let Some(weights) = image.stage_weights.body(stage) {
                    image.trust_weight = weights.trust_weight;
                    image.sample_trust = weights.sample_trust.clone();
                }
                image.exposure_hint =
                    body_state.xi(image.exposure_mode) + image.exposure_hint.clamp(-8.0, 8.0);
                image
            })
            .collect();
        let template = state.response.clone().or_else(|| realization.model.clone());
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
        let problem = Problem::new_with_rows(&filtered, &rows, &options.fit)?;
        let response_count = problem.parameter_ids.len();
        if state.coefficients.len() != response_count {
            let mut params = Params::initial(problem.layout.clone(), problem.contributors.len());
            if let Some(model) = &template {
                fit::seed_response_params(&problem, &mut params, model);
            }
            state.coefficients = params.theta[problem.layout.response.clone()].to_vec();
        }
        realization_states[state_index] = state;
        let layout = body_layout(
            active,
            &modes,
            &wb_modes,
            gauge,
            designated,
            delta_free,
            fixed_body,
            response_count,
            problem.layout.total,
        );
        sample_cost += problem.samples.len() as f64;
        let spaces: Vec<RgbSpace> = problem.images.iter().map(|image| image.space).collect();
        blocks.push(BodyBlock {
            realization_index,
            state_index,
            active: active.clone(),
            problem,
            spaces,
            layout,
            template,
        });
    }
    let shared_total = blocks
        .first()
        .map_or(0, |block| block.layout.shared_total());
    Ok(BodyObjective {
        blocks,
        shared_total,
        sample_cost,
    })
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
        passes.push(body_pass(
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
            states(block.state_index),
            sigma,
            contributors,
            options,
            precision,
            index == 0 && !fixed_body,
            gauge,
        )?);
    }
    Ok(passes)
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
    remaining: &mut f64,
    delta_gauge: Option<&DeltaGaugeTerm>,
) -> Result<BodyOutcome> {
    let fixed_body = options.body_pin.fixed();
    let mut pairs = vec![Vec::new(); contributors.len()];
    let mut evaluations = 0usize;
    let precision = body
        .transform
        .covariance()
        .precision()
        .map_err(|error| FitError::Hierarchy(format!("delta prior: {error}")))?;
    let objective = build_body_objective(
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
    )?;
    if objective.blocks.is_empty() {
        return Ok(BodyOutcome {
            pairs,
            evaluations,
            decrement: Some(0.0),
            exhausted: false,
            plateau: true,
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
            exhausted: true,
            plateau: false,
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
        return Err(FitError::Hierarchy(
            "body samples left the inverse domain".to_string(),
        ));
    }
    let mut cost: f64 = passes.iter().map(|pass| pass.cost).sum();
    let mut recent = vec![cost];
    let mut damping = 1e-3_f64;
    let entry_body = body_state.clone();
    let entry_states: Vec<RealizationState> = objective
        .blocks
        .iter()
        .map(|block| realization_states[block.state_index].clone())
        .collect();
    let recipe_check = if !include_recipe
        && body.realizations.iter().any(|realization| {
            realization
                .images
                .iter()
                .any(|tag| tag.image.intent == ImageIntent::Recipe)
        }) {
        let mut check_states = realization_states.to_vec();
        let mut check_body = body_state.clone();
        Some(build_body_objective(
            body,
            state_indices,
            &mut check_states,
            &mut check_body,
            gauge,
            designated,
            delta_free,
            options,
            true,
            fixed_body,
        )?)
    } else {
        None
    };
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
        let mut trial_feasible = trial_passes.iter().all(|pass| !pass.infeasible);
        if trial_feasible && let Some(check) = &recipe_check {
            if *remaining < check.sample_cost {
                exhausted = true;
                break;
            } else {
                *remaining -= check.sample_cost;
                let check_passes = body_pass_objective(
                    check,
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
                trial_feasible = check_passes.iter().all(|pass| !pass.infeasible);
            }
        }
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
                Vec::new(),
            )
            .model;
            realization_states[block.state_index].response = Some(response);
        }
    }
    #[cfg(test)]
    if let Some((state, states)) = take_body_final() {
        *body_state = state;
        for (index, state) in states.into_iter().enumerate() {
            if index < realization_states.len() {
                realization_states[index] = state;
            }
        }
    }
    if !include_recipe
        && body.realizations.iter().any(|realization| {
            realization
                .images
                .iter()
                .any(|tag| tag.image.intent == ImageIntent::Recipe)
        })
    {
        let mut check_states = realization_states.to_vec();
        let mut check_body = body_state.clone();
        let check = build_body_objective(
            body,
            state_indices,
            &mut check_states,
            &mut check_body,
            gauge,
            designated,
            delta_free,
            options,
            true,
            fixed_body,
        )?;
        if !check.blocks.is_empty() && *remaining >= check.sample_cost {
            *remaining -= check.sample_cost;
            let check_passes = body_pass_objective(
                &check,
                body,
                &check_body,
                |index| &check_states[index],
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
            if check_passes.iter().any(|pass| pass.infeasible) {
                *body_state = entry_body;
                for (block, state) in objective.blocks.iter().zip(entry_states) {
                    realization_states[block.state_index] = state;
                }
                return Ok(BodyOutcome {
                    pairs,
                    evaluations,
                    decrement: None,
                    exhausted: false,
                    plateau: false,
                });
            }
        }
    }
    for pass in &passes {
        for (slot, list) in pairs.iter_mut().enumerate() {
            list.extend(pass.pairs[slot].iter().copied());
        }
    }
    Ok(BodyOutcome {
        pairs,
        evaluations,
        decrement,
        exhausted,
        plateau,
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
    if s >= 6 {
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
            shared[*index] = 1.0 / (options.fit.wb_prior_sd * options.fit.wb_prior_sd);
        }
    }
    let exposure = 1.0 / (options.fit.exposure_prior_sd * options.fit.exposure_prior_sd);
    let wb = 1.0 / (options.fit.wb_prior_sd * options.fit.wb_prior_sd);
    let (_, clip_sd) = options.fit.clip_prior;
    let locals = objective
        .blocks
        .iter()
        .map(|block| {
            let mut floor = vec![0.0_f64; block.layout.local_total()];
            floor[block.layout.clip - s] = 1.0 / (clip_sd * clip_sd);
            for columns in &block.layout.image {
                floor[columns[0] - s] = exposure;
                floor[columns[1] - s] = wb;
                floor[columns[2] - s] = wb;
            }
            for index in &block.layout.response {
                floor[*index - s] = RESPONSE_PRIOR_PRECISION;
            }
            floor
        })
        .collect();
    (shared, locals)
}

fn certificate_work(
    passes: &[BodyPass],
    layouts: &[BodyLayout],
    residual: &[f64],
) -> CertificateWork {
    let dim = layouts.first().map_or(0, BodyLayout::shared_total)
        + layouts.iter().map(BodyLayout::local_total).sum::<usize>();
    let gradient = passes
        .iter()
        .flat_map(|pass| pass.gradient.iter())
        .fold(0.0_f64, |acc, value| acc.max(value.abs()));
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
    let mut err_gradient_norm_sq = 0.0;
    for index in 0..s {
        let scale: f64 = passes.iter().map(|pass| pass.gradient[index].abs()).sum();
        let block_error: f64 = passes.iter().map(|pass| pass.gradient_error[index]).sum();
        err_gradient[index] = roundoff_gamma(passes.len()) * scale + block_error;
        gradient_norm_sq += gradient[index] * gradient[index];
        err_gradient_norm_sq += err_gradient[index] * err_gradient[index];
    }
    for pass in passes {
        for value in &pass.gradient[s..] {
            gradient_norm_sq += *value * *value;
        }
        for value in &pass.gradient_error[s..] {
            err_gradient_norm_sq += *value * *value;
        }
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
            let err_value = pass.gradient_error[s + index] + err_curvature;
            let value = -pass.gradient[s + index] - curvature;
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
        let norm = gradient_norm_sq.sqrt();
        let error = err_gradient_norm_sq.sqrt();
        (norm * error + 0.5 * error * error) / floor_min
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
    let work = Some(certificate_work(passes, layouts, &residual));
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
    match report.certificate {
        StationarityCertificate::CertifiedStationary { upper } => Some(upper.get()),
        StationarityCertificate::CertifiedNonstationary { .. } => None,
        StationarityCertificate::Unresolved { .. } => {
            report.bounds.map(|bounds| bounds.upper.get())
        }
    }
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
) -> StationarityReport {
    let fixed_body = options.body_pin.fixed();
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
        let precision = match body.transform.covariance().precision() {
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
            groups
                .iter()
                .find(|members| members.contains(&body_index))
                .is_some_and(|members| members.len() > 1),
            options,
            include_recipe,
            fixed_body,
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
        let delta_gauge = delta_gauge_term(
            &input.bodies,
            &groups[component],
            body_index,
            body_states,
            gauge,
        );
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

/// Recertify every family against the finalized body, firmware and gauge state.
#[allow(clippy::too_many_arguments)]
fn certify_families(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    sigma: &[f64],
    contributors: &[ContributorId],
    family_theta: &BTreeMap<LookId, Vec<f64>>,
    family_lambdas: &BTreeMap<LookId, StageLambdas>,
    family_results: &BTreeMap<LookId, fit::LookOnlyResult>,
    options: &HierOptions,
    evaluations: &mut usize,
    remaining: &mut f64,
) -> Result<BTreeMap<LookId, StationarityReport>> {
    let mut reports = BTreeMap::new();
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(result) = family_results.get(family_id) else {
            continue;
        };
        let designated_body = family_designated(&input.bodies, groups, gauges, family_id);
        let pool = family_pool(
            family_id,
            None,
            &input.bodies,
            state_indices,
            body_states,
            realization_states,
            false,
            false,
            designated_body.as_deref(),
            firmware,
        );
        if pool.images.is_empty() {
            continue;
        }
        let theta = family_theta.get(family_id).map(Vec::as_slice);
        let nuisances = pool_nuisances(&pool, realization_states);
        let lambdas = family_lambdas
            .get(family_id)
            .copied()
            .unwrap_or(options.fit.initial_lambdas);
        let report = match fit::certify_look_rows(
            &pool.images,
            &options.fit,
            Some(&result.look),
            pool.nominal_clip.unwrap_or(0.03),
            &pool.rows,
            theta,
            Some(&nuisances),
            lambdas,
            &sigma_pairs(contributors, sigma),
            evaluations,
            remaining,
        ) {
            Ok(report) => report,
            Err(_) => StationarityReport {
                origin: CertificateOrigin::PostFitRecertification,
                certificate: StationarityCertificate::Unresolved {
                    termination: CertificateTermination::InvalidObjective,
                },
                work: None,
                bounds: None,
            },
        };
        reports.insert(family_id.clone(), report);
    }
    Ok(reports)
}

fn certified_reports(
    reports: &BTreeMap<LookId, StationarityReport>,
) -> (Option<StationarityReport>, bool) {
    let certificate = reports
        .values()
        .copied()
        .find(|report| !report.certificate.is_certified_stationary())
        .or_else(|| reports.values().next().copied());
    let certified = !reports.is_empty()
        && reports
            .values()
            .all(|report| report.certificate.is_certified_stationary());
    (certificate, certified)
}

/// Diagnostic line for a hierarchical family or body certificate.
fn print_hier_certificate(scope: &str, family: Option<&LookId>, report: &StationarityReport) {
    let (verdict, bound) = match report.certificate {
        StationarityCertificate::CertifiedStationary { upper } => ("stationary", upper.get()),
        StationarityCertificate::CertifiedNonstationary { lower } => ("nonstationary", lower.get()),
        StationarityCertificate::Unresolved { termination } => {
            eprintln!(
                "hier {scope} {family:?} verdict unresolved termination {}",
                termination.label()
            );
            return;
        }
    };
    eprintln!("hier {scope} {family:?} verdict {verdict} bound {bound:.9e}");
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
        None,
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

#[cfg(test)]
thread_local! {
    static BODY_FINAL: std::cell::RefCell<Option<(BodyState, Vec<RealizationState>)>> = const { std::cell::RefCell::new(None) };
}

/// Test-only injection of the state a body fit leaves, before its recipe-row check.
#[cfg(test)]
fn set_body_final(state: Option<(BodyState, Vec<RealizationState>)>) {
    BODY_FINAL.with(|slot| *slot.borrow_mut() = state);
}

#[cfg(test)]
fn take_body_final() -> Option<(BodyState, Vec<RealizationState>)> {
    BODY_FINAL.with(|slot| slot.borrow_mut().take())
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
    options: &'a HierOptions,
}

/// Sample work and pass count charged by a trial.
struct TrialWork<'a> {
    remaining: &'a mut f64,
    evaluations: &'a mut usize,
}

impl TrialContext<'_> {
    /// Whether every family row the given bodies contribute to stays inside the evaluator
    /// domain with `candidate` in force. Recipe rows are included: a row constrains every
    /// block whatever its weight in one of them.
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
                    .any(|realization| &realization.target.family == family_id)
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
                true,
                true,
                designated_body.as_deref(),
                self.firmware,
            );
            if pool.images.is_empty() {
                continue;
            }
            let feasible = fit::look_rows_feasible(
                &pool.images,
                &pool.rows,
                pool.nominal_clip.unwrap_or(0.03),
                look,
                &self.options.fit,
                &sigma_pairs(self.contributors, self.sigma),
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
                changed |= enforce_body_gauge(&mut candidate[*index], gauge, designated);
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

fn update_sigma(sigma: &mut [f64], pairs: &[Vec<(f64, f64)>], options: &FitOptions) {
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
            let variance = libm::exp(2.0 * mid);
            let mut derivative = 2.0 * a - 2.0 * b * libm::exp(-2.0 * mid);
            for (weight, squared) in list {
                let u = squared / (nu * variance);
                derivative += weight * (3.0 - (nu + 3.0) * u / (1.0 + u));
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
    let slopes = tone_slopes(look);
    let mut per_image: Vec<Vec<crate::epoch::SampleProjection>> = vec![Vec::new(); images.len()];
    let mut jac = Jac::default();
    for sample in &problem.samples {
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
            1.0,
            &slopes,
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
    Ok(images
        .iter()
        .enumerate()
        .map(|(index, _)| crate::epoch::ImageProjection {
            group: groups[&firmware[index]],
            samples: per_image[index].clone(),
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
    let slopes = tone_slopes(look);
    let probes = looklab_model::probes::v1();
    let mut jac = Jac::default();
    let mut out = Vec::with_capacity(probes.probes.len());
    for probe in &probes.probes {
        let _ = crate::predict::evaluate_probe(look, &layout, probe.xyz, &slopes, &mut jac);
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
    firmware: Vec<FirmwareId>,
    nominal_clip: Option<f64>,
    /// `(realization state index, image index within the realization, body mode offset)` per pool image.
    origins: Vec<(usize, usize, f64)>,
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
                if !include_recipe && tag.image.intent != ImageIntent::Native {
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
                let mut image = tag.image.clone();
                if let Some(weights) = image.stage_weights.look() {
                    image.trust_weight = weights.trust_weight;
                    image.sample_trust = weights.sample_trust.clone();
                }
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
                rows.push(RowModel {
                    group,
                    model: state.response.as_ref(),
                    clip_k: state.clip,
                    firmware: firmware_offsets
                        .get(&FamilyFirmwareId {
                            family: family.clone(),
                            firmware: tag.firmware.clone(),
                        })
                        .copied()
                        .unwrap_or([0.0; 2]),
                    eligible_transform: tag.image.transform,
                    eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                });
                clips.push(state.clip);
                firmware.push(tag.firmware.clone());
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

/// Adds the held-out model-error term and its evidence cause to a family's probes
/// (docs/02 §5). A pool with fewer than two held-out units publishes all-unsupported.
/// A fold fit or nuisance conditioning failure is not converged this round and returns
/// false, which blocks numerical publication.
#[allow(clippy::too_many_arguments)]
fn apply_family_model_error(
    probes: &mut ProbeUncertainty,
    pool: &FamilyPool<'_>,
    look: &Look,
    density: &Density,
    space: RgbSpace,
    options: &FitOptions,
    clip_k: f64,
    previous: Option<&PreviousSupport>,
) -> bool {
    // The family fit is look-only, so the held-out refits carry no shared response model.
    match crate::model_error::estimate_model_error(
        &pool.images,
        &pool.groups,
        None,
        options,
        clip_k,
    ) {
        Ok(field) => {
            crate::model_error::apply_model_error(
                probes, &field, look, density, space, options, clip_k, previous,
            );
            true
        }
        Err(FitError::NoModelErrorEvidence) => {
            clear_published_support(probes);
            true
        }
        Err(FitError::ModelErrorFailed) => {
            clear_published_support(probes);
            false
        }
        Err(_) => {
            clear_published_support(probes);
            false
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
    firmware: &[FirmwareId],
    clips: &[f64],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &FitOptions,
    firmware_prior_sd: [f64; FIRMWARE_PARAMETERS],
    remaining: &mut f64,
) -> Result<Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])>> {
    if pool.is_empty() {
        return Ok(Vec::new());
    }
    // The estimator reads the same retained rows as the conditional Look solve. Eligibility
    // uses the authoritative transform and hint, not the body-modified pool state.
    let Ok(problem) = Problem::new_with_rows(pool, rows, options) else {
        return Ok(Vec::new());
    };
    let samples = problem.samples.len() as f64;
    if *remaining < samples {
        return Ok(Vec::new());
    }
    *remaining -= samples;
    let layout = problem.layout.clone();
    let slopes = tone_slopes(base_look);
    // The estimate is a step from the kept per-image offset, so linearise there.
    let shifted: Vec<Look> = problem
        .firmware
        .iter()
        .map(|offset| firmware_look(base_look, *offset))
        .collect();
    let mut blocks: BTreeMap<FirmwareId, ([[f64; 2]; 2], [f64; 2])> = BTreeMap::new();
    let mut current_offsets: BTreeMap<FirmwareId, [f64; FIRMWARE_PARAMETERS]> = BTreeMap::new();
    let mut jac = Jac::default();
    for sample in &problem.samples {
        let index = sample.image as usize;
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
        let evaluated = evaluate_sample(
            &shifted[index],
            &layout,
            &context,
            &columns,
            sample.rgb,
            clips[index],
            1.0,
            &slopes,
            &[],
            &sample.target,
            &mut jac,
        );
        require_feasible_projection(&evaluated, "firmware estimate")?;
        let residual = evaluated.residual;
        let squared =
            residual[0] * residual[0] + residual[1] * residual[1] + residual[2] * residual[2];
        let contributor = contributor_index(contributors, pool[index].contributor);
        let variance = libm::exp(2.0 * sigma[contributor]);
        let alpha = (options.nu + 3.0) / (options.nu * variance + squared);
        let weight = sample.weight * alpha;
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

/// Native and recipe rows of one family, for feasibility checks that must cover every row
/// a later block evaluates under the same frozen Look and firmware offsets.
#[allow(clippy::too_many_arguments)]
fn feasibility_pool<'a>(
    input: &'a HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &'a [RealizationState],
    groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    family: &LookId,
) -> Option<FamilyPool<'a>> {
    if !has_recipe(&input.bodies) {
        return None;
    }
    let designated_body = family_designated(&input.bodies, groups, gauges, family);
    let pool = family_pool(
        family,
        None,
        &input.bodies,
        state_indices,
        body_states,
        realization_states,
        true,
        true,
        designated_body.as_deref(),
        firmware,
    );
    (!pool.images.is_empty()).then_some(pool)
}

/// Whether `offset` keeps every retained row tagged with `id` inside the evaluator domain.
#[allow(clippy::too_many_arguments)]
fn firmware_offset_feasible(
    look: &Look,
    images: &[FitImage],
    rows: &[RowModel<'_>],
    firmware: &[FirmwareId],
    id: &FirmwareId,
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

fn initial_sigma(contributors: &[ContributorId], shared: &[(ContributorId, f64)]) -> Vec<f64> {
    contributors
        .iter()
        .map(|id| {
            shared
                .iter()
                .find(|(candidate, _)| candidate == id)
                .map_or(libm::log(1.5), |(_, variance)| {
                    libm::log((*variance).max(1e-6))
                })
        })
        .collect()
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

fn components(bodies: &[BodyData]) -> Vec<Vec<usize>> {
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

fn designated_body(bodies: &[BodyData], members: &[usize]) -> usize {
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
        .max_by_key(|index| (bodies[*index].native_samples(), usize::MAX - *index))
        .unwrap_or(members[0])
}

fn gauge_bindings(
    bodies: &[BodyData],
    groups: &[Vec<usize>],
    persisted: &[ComponentGauge],
    scopes: &[GaugeScope],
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
                let chosen = designated_body(bodies, members);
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

fn realization_parameters(
    realization: &RealizationData,
    state: &RealizationState,
    recipe_fitted: bool,
) -> RealizationParameters {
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
    RealizationParameters {
        id: realization.id.clone(),
        target: realization.target.clone(),
        clip_k: state.clip,
        images,
        model: state.response.clone(),
        recipe_fitted,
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

fn fingerprint(input: &HierInput, options: &HierOptions) -> HierFingerprint {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for family in &input.families {
        family.target.hash(&mut hasher);
        match &family.mode {
            FamilyMode::Fit { .. } => 0u8.hash(&mut hasher),
            FamilyMode::Pinned(_) => 1u8.hash(&mut hasher),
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
                image.contributor.hash(&mut hasher);
                image.exposure_mode.hash(&mut hasher);
                image.exposure_hint.to_bits().hash(&mut hasher);
                image.trust_weight.to_bits().hash(&mut hasher);
                (image.intent == ImageIntent::Recipe).hash(&mut hasher);
                format!("{:?}", image.settings).hash(&mut hasher);
                format!("{:?}", image.setting_source).hash(&mut hasher);
                format!("{:?}", image.samples.header()).hash(&mut hasher);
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
                    for value in trust {
                        value.to_bits().hash(&mut hasher);
                    }
                }
                format!("{:?}", image.stage_weights).hash(&mut hasher);
            }
        }
    }
    format!("{:?}", options.fit).hash(&mut hasher);
    options.outer_iterations.hash(&mut hasher);
    options.body_iterations.hash(&mut hasher);
    format!("{:?}", options.body_pin).hash(&mut hasher);
    for value in options.firmware_prior_sd {
        value.to_bits().hash(&mut hasher);
    }
    format!("{:?}", options.anchor).hash(&mut hasher);
    format!("{:?}", options.gauges).hash(&mut hasher);
    format!("{:?}", options.gauge_scopes).hash(&mut hasher);
    for (id, variance) in &options.shared_sigma {
        id.hash(&mut hasher);
        variance.to_bits().hash(&mut hasher);
    }
    for (id, offset) in &options.firmware {
        id.hash(&mut hasher);
        for value in offset {
            value.to_bits().hash(&mut hasher);
        }
    }
    HierStateGeneration::CURRENT.0.hash(&mut hasher);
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
    }
}

fn family_firmware_offsets(
    family: &LookId,
    tags: &[FirmwareId],
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
) -> Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])> {
    let mut out: Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])> = Vec::new();
    for id in tags {
        if let Some(offset) = firmware.get(&FamilyFirmwareId {
            family: family.clone(),
            firmware: id.clone(),
        }) && !out.iter().any(|(known, _)| known == id)
        {
            out.push((id.clone(), *offset));
        }
    }
    out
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
                bodies[*index]
                    .realizations
                    .iter()
                    .any(|realization| &realization.target.family == family)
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
                    body.realizations[realization_index].images.len(),
                );
            }
        }
    }
    for resume in &state.families {
        family_theta.insert(resume.target.family.clone(), resume.theta.clone());
        family_lambdas.insert(resume.target.family.clone(), resume.lambdas);
        if let Some(final_state) = resume.final_state {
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
    family_results: &BTreeMap<LookId, fit::LookOnlyResult>,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    contributors: &[ContributorId],
    sigma: &[f64],
    body_decrement: Option<f64>,
    families_certified: bool,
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
            });
            published_realizations.push(RealizationResume {
                id: realization.id.clone(),
                target: realization.target.clone(),
                state: published_realization_states[state_index].to_warm(realization),
                recipe_fitted,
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
            final_state: result.final_state,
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
        converged,
    }
}

#[cfg(test)]
thread_local! {
    static FIRMWARE_ESTIMATE_OVERRIDE:
        std::cell::RefCell<Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn set_firmware_estimate_override(values: Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])>) {
    FIRMWARE_ESTIMATE_OVERRIDE.with(|queue| *queue.borrow_mut() = values);
}

#[cfg(test)]
fn apply_firmware_estimate_override(
    mut offsets: Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])>,
) -> Vec<(FirmwareId, [f64; FIRMWARE_PARAMETERS])> {
    FIRMWARE_ESTIMATE_OVERRIDE.with(|queue| {
        let mut queue = queue.borrow_mut();
        for (id, offset) in offsets.iter_mut() {
            if let Some(position) = queue.iter().position(|(candidate, _)| candidate == id) {
                let (_, value) = queue.remove(position);
                *offset = value;
            }
        }
    });
    offsets
}

/// Fit every family from its native evidence, then run the recipe stage with
/// every family target frozen.
pub fn fit_hierarchical(input: &HierInput, options: &HierOptions) -> Result<HierarchicalFit> {
    validate(input)?;
    if options.body_pin.fixed() {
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
    let groups = components(&input.bodies);
    let bindings = gauge_bindings(
        &input.bodies,
        &groups,
        &options.gauges,
        &options.gauge_scopes,
    )?;
    let gauges: Vec<ComponentGauge> = bindings
        .iter()
        .map(|binding| binding.gauge.clone())
        .collect();
    let designated = designated_bodies(&input.bodies, &gauges);
    let contributors = contributors_of(&input.bodies);
    let fingerprint = fingerprint(input, options);
    if let Some(state) = &options.resume
        && (state.generation != HierStateGeneration::CURRENT || state.fingerprint != fingerprint)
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
                .map(|realization| RealizationState::initial(realization, 0.03))
        })
        .collect();
    let mut sigma = initial_sigma(&contributors, &options.shared_sigma);
    let mut firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]> =
        options.firmware.iter().cloned().collect();
    let mut family_theta: BTreeMap<LookId, Vec<f64>> = BTreeMap::new();
    let mut family_lambdas: BTreeMap<LookId, StageLambdas> = BTreeMap::new();
    let mut family_final_state: BTreeMap<LookId, FinalStageState> = BTreeMap::new();
    let mut family_results: BTreeMap<LookId, fit::LookOnlyResult> = BTreeMap::new();
    let mut deferred_probes: BTreeMap<LookId, fit::DeferredProbes> = BTreeMap::new();
    let mut look_map: BTreeMap<LookId, Look> = BTreeMap::new();
    let mut completed_outer = 0usize;
    let mut last_body_decrement = None;
    if let Some(state) = &options.resume {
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
    let mut evaluations = 0usize;
    let mut remaining = options.fit.sweep_budget;
    for family in &input.families {
        let family_id = &family.target.family;
        if look_map.contains_key(family_id) {
            continue;
        }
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
        );
        if pool.images.is_empty() {
            return Err(FitError::NoImages);
        }
        let initial = match &family.mode {
            FamilyMode::Fit { initial } => initial.as_ref(),
            FamilyMode::Pinned(_) => unreachable!("validated free family mode"),
        };
        let theta = family_theta.get(family_id).map(Vec::as_slice);
        let nuisances = pool_nuisances(&pool, &realization_states);
        let lambdas = family_lambdas.get(family_id).copied();
        let radius = family_final_state.get(family_id).copied();
        let scales = sigma_pairs(&contributors, &sigma);
        let full_pool = feasibility_pool(
            input,
            &state_indices,
            &body_states,
            &realization_states,
            &groups,
            &gauges,
            &firmware,
            family_id,
        );
        let feasibility = full_pool.as_ref().map(|full| fit::LookFeasibilityRows {
            images: &full.images,
            rows: &full.rows,
            clip_k: full.nominal_clip.unwrap_or(0.03),
        });
        let mut deferred = None;
        let result = fit::run_look_only_rows(
            &pool.images,
            &options.fit,
            initial,
            pool.nominal_clip.unwrap_or(0.03),
            &pool.rows,
            feasibility,
            family.previous_support.as_ref(),
            theta,
            Some(&nuisances),
            lambdas,
            radius,
            true,
            &scales,
            &mut remaining,
            fit::ProbeRequest::Defer(&mut deferred),
        )?;
        evaluations += result.evaluations;
        let layout = Problem::new_with_rows(&pool.images, &pool.rows, &options.fit)?.layout;
        let origins = pool.origins.clone();
        drop(pool);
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
        if let Some(inputs) = deferred {
            deferred_probes.insert(family_id.clone(), inputs);
        }
    }

    let mut outer_iterations = completed_outer;
    let mut converged = false;
    let mut exhausted = false;
    let mut last_change = f64::INFINITY;
    let mut last_body_plateau = false;
    let invocation_end = completed_outer + options.outer_iterations.max(1);
    for iteration in completed_outer..invocation_end {
        outer_iterations = iteration + 1;
        {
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
        let mut all_pairs: Vec<Vec<(f64, f64)>> = vec![Vec::new(); contributors.len()];
        let mut body_decrement: Option<f64> = Some(0.0);
        let mut body_plateau = true;
        for (component, members) in groups.iter().enumerate() {
            if crate::fit::fit_diag() {
                eprintln!(
                    "hier component {component} bodies {} recipe false",
                    members.len()
                );
            }
            let gauge = &gauges[component];
            for index in members {
                let delta_gauge =
                    delta_gauge_term(&input.bodies, members, *index, &body_states, gauge);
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
                    &mut remaining,
                    delta_gauge.as_ref(),
                )?;
                for (slot, list) in all_pairs.iter_mut().enumerate() {
                    list.extend(outcome.pairs[slot].iter().copied());
                }
                evaluations += outcome.evaluations;
                body_plateau &= outcome.plateau;
                if outcome.exhausted {
                    exhausted = true;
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
            if !gauge.anchored_delta {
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
                    options,
                };
                let mut work = TrialWork {
                    remaining: &mut remaining,
                    evaluations: &mut evaluations,
                };
                let _ = (&trial, &mut work);
            }
        }
        if exhausted {
            break;
        }
        let previous_sigma = sigma.clone();
        update_sigma(&mut sigma, &all_pairs, &options.fit);
        last_body_decrement = body_decrement;
        if remaining <= 0.0 {
            exhausted = true;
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
        for family in &input.families {
            let family_id = &family.target.family;
            let Some(look) = look_map.get(family_id) else {
                continue;
            };
            let designated_body = family_designated(&input.bodies, &groups, &gauges, family_id);
            let pool = family_pool(
                family_id,
                None,
                &input.bodies,
                &state_indices,
                &body_states,
                &realization_states,
                false,
                true,
                designated_body.as_deref(),
                &firmware,
            );
            if pool.images.is_empty() {
                continue;
            }
            let offsets = estimate_firmware(
                look,
                &pool.images,
                &pool.rows,
                &pool.firmware,
                &pool.clips,
                &sigma,
                &contributors,
                &options.fit,
                options.firmware_prior_sd,
                &mut remaining,
            )?;
            #[cfg(test)]
            let offsets = apply_firmware_estimate_override(offsets);
            let full_pool = feasibility_pool(
                input,
                &state_indices,
                &body_states,
                &realization_states,
                &groups,
                &gauges,
                &firmware,
                family_id,
            );
            for (id, offset) in &offsets {
                let key = FamilyFirmwareId {
                    family: family_id.clone(),
                    firmware: id.clone(),
                };
                let previous = firmware.get(&key).copied().unwrap_or([0.0; 2]);
                if *offset == previous {
                    continue;
                }
                let (images, rows, tags, clip) = match &full_pool {
                    Some(full) => (
                        &full.images[..],
                        &full.rows[..],
                        &full.firmware[..],
                        full.nominal_clip.unwrap_or(0.03),
                    ),
                    None => (
                        &pool.images[..],
                        &pool.rows[..],
                        &pool.firmware[..],
                        pool.nominal_clip.unwrap_or(0.03),
                    ),
                };
                let feasible = firmware_offset_feasible(
                    look,
                    images,
                    rows,
                    tags,
                    id,
                    *offset,
                    clip,
                    &options.fit,
                    &sigma_pairs(&contributors, &sigma),
                    &mut remaining,
                    &mut evaluations,
                )?;
                if feasible {
                    firmware.insert(key, *offset);
                }
            }
        }
        for family in &input.families {
            let family_id = &family.target.family;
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
            );
            if pool.images.is_empty() {
                continue;
            }
            let warm = look_map.get(family_id);
            let full_pool = feasibility_pool(
                input,
                &state_indices,
                &body_states,
                &realization_states,
                &groups,
                &gauges,
                &firmware,
                family_id,
            );
            let feasibility = full_pool.as_ref().map(|full| fit::LookFeasibilityRows {
                images: &full.images,
                rows: &full.rows,
                clip_k: full.nominal_clip.unwrap_or(0.03),
            });
            let nuisances = pool_nuisances(&pool, &realization_states);
            let mut deferred = None;
            let result = fit::run_look_only_rows(
                &pool.images,
                &options.fit,
                warm,
                pool.nominal_clip.unwrap_or(0.03),
                &pool.rows,
                feasibility,
                family.previous_support.as_ref(),
                family_theta.get(family_id).map(Vec::as_slice),
                Some(&nuisances),
                family_lambdas.get(family_id).copied(),
                family_final_state.get(family_id).copied(),
                true,
                &sigma_pairs(&contributors, &sigma),
                &mut remaining,
                fit::ProbeRequest::Defer(&mut deferred),
            )?;
            evaluations += result.evaluations;
            let layout = Problem::new_with_rows(&pool.images, &pool.rows, &options.fit)?.layout;
            let origins = pool.origins.clone();
            drop(pool);
            apply_family_theta(&result.theta, &layout, &origins, &mut realization_states);
            if let Some(state) = result.final_state {
                family_final_state.insert(family_id.clone(), state);
            } else {
                family_final_state.remove(family_id);
            }
            if let Some(previous) = warm {
                change = change.max(look_distance(previous, &result.look));
            }
            family_theta.insert(family_id.clone(), result.theta.clone());
            family_lambdas.insert(family_id.clone(), result.lambdas);
            look_map.insert(family_id.clone(), result.look.clone());
            family_results.insert(family_id.clone(), result);
            if let Some(inputs) = deferred {
                deferred_probes.insert(family_id.clone(), inputs);
            }
        }
        if remaining <= 0.0 {
            exhausted = true;
        }
        last_change = change;
        last_body_plateau = body_plateau;
        if change < 1e-5 && body_plateau && !exhausted {
            converged = true;
            break;
        }
        if exhausted {
            break;
        }
    }

    if outer_iterations == completed_outer {
        converged = options.resume.as_ref().is_some_and(|state| state.converged);
    }
    {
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
            options,
        };
        let mut work = TrialWork {
            remaining: &mut remaining,
            evaluations: &mut evaluations,
        };
        if !trial.apply_pins(&mut body_states, &mut work)? {
            converged = false;
        }
    }
    let mut joint_reports = Vec::new();
    let mut joint_converged = true;
    for (component, members) in groups.iter().enumerate() {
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
        ) else {
            joint_converged = false;
            continue;
        };
        let mut radius = None;
        let mut positive_radius = None;
        let mut gradient_scale = None;
        let mut cert_warm = None;
        let mut recent: Vec<f64> = Vec::new();
        let mut certified = false;
        let mut joint_sweeps = 0usize;
        let mut linear = match problem.linearize() {
            Ok(linear) => linear,
            Err(_) => {
                joint_converged = false;
                continue;
            }
        };
        for sweep in 0..options.fit.max_sweeps {
            joint_sweeps += 1;
            let mut next_sigma = sigma.clone();
            update_sigma(&mut next_sigma, &linear.pairs, &options.fit);
            let moved = next_sigma
                .iter()
                .zip(&sigma)
                .map(|(current, previous)| (current - previous).abs())
                .fold(0.0_f64, f64::max);
            if moved > 1e-6 {
                sigma = next_sigma;
                problem.set_sigma(&sigma);
                linear = match problem.linearize() {
                    Ok(linear) => linear,
                    Err(_) => {
                        joint_converged = false;
                        break;
                    }
                };
            }
            recent.push(linear.cost);
            if recent.len() > 5 {
                recent.remove(0);
            }
            let plateau = recent.len() >= 5
                && (recent[0] - recent[recent.len() - 1]).abs() <= 1e-3 * recent[0].abs().max(1.0);
            // One factorization per linearization serves the plateau certificate,
            // the trust-region preconditioner and the convergence certificate.
            let solve = fit::JointSolve::new(&linear.model, 0.0).ok();
            if plateau {
                if let Some(solve) = &solve {
                    let report = fit::certified_bound(
                        &linear.model,
                        solve,
                        &mut cert_warm,
                        CertificateOrigin::FinalStage,
                    );
                    if report.certificate.is_certified_stationary() {
                        joint_reports.push(report);
                        certified = true;
                        break;
                    }
                }
            }
            let theta = problem.theta().to_vec();
            let cost = linear.cost;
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
            let before_evaluations = evaluations;
            let outcome = fit::component_attempts(
                &linear.model,
                &theta,
                cost,
                &mut radius,
                &mut positive_radius,
                &mut gradient_scale,
                &mut cert_warm,
                &mut evaluations,
                &mut remaining,
                problem.samples(),
                options.fit.sweep_budget,
                solve.as_ref(),
                &mut evaluate,
                &mut full,
            );
            if crate::fit::fit_diag() {
                let (label, step, iterations) = match &outcome {
                    fit::ComponentStepOutcome::Accepted {
                        step, iterations, ..
                    } => ("Accepted", *step, *iterations),
                    fit::ComponentStepOutcome::Stationary(_) => ("Stationary", "-", 0),
                    fit::ComponentStepOutcome::Stalled => ("Stalled", "-", 0),
                    fit::ComponentStepOutcome::Budget => ("Budget", "-", 0),
                };
                eprintln!(
                    "hier joint component {component} sweep {sweep} outcome {label} step {step} iterations {iterations} evaluations {} rows {} remaining {remaining:.3e}",
                    evaluations - before_evaluations,
                    linear.model.rows.len()
                );
            }
            match outcome {
                fit::ComponentStepOutcome::Accepted { theta, .. } => {
                    problem.set_theta(theta);
                    let mut next_sigma = sigma.clone();
                    update_sigma(&mut next_sigma, &linear.pairs, &options.fit);
                    sigma = next_sigma;
                    problem.set_sigma(&sigma);
                    linear = match problem.linearize() {
                        Ok(linear) => linear,
                        Err(_) => {
                            joint_converged = false;
                            break;
                        }
                    };
                }
                fit::ComponentStepOutcome::Stationary(report) => {
                    joint_reports.push(report);
                    certified = true;
                    break;
                }
                fit::ComponentStepOutcome::Stalled | fit::ComponentStepOutcome::Budget => {
                    joint_converged = false;
                    break;
                }
            }
        }
        if crate::fit::fit_diag() {
            eprintln!(
                "hier joint component {component} sweeps {joint_sweeps} certified {certified}"
            );
        }
        if !certified {
            joint_converged = false;
        }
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
            }
        }
    }
    converged = joint_converged;
    let joint_certificate = if joint_reports.is_empty() {
        None
    } else {
        Some(combine_body_certificates(joint_reports.clone()))
    };
    let mut native_body_certificate = joint_certificate;
    let mut native_body_certified = joint_converged;
    let family_certificate = joint_certificate.clone();
    let certified_families = joint_converged;
    if crate::fit::fit_diag() && std::env::var_os("LOOKLAB_HIER_SHIFT").is_some() {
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
    let mut final_family_publications: BTreeMap<LookId, (ProbeUncertainty, Density, RgbSpace)> =
        BTreeMap::new();
    let mut probes_bound = true;
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(result) = family_results.get(family_id) else {
            continue;
        };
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
        );
        if pool.images.is_empty() {
            continue;
        }
        let problem = match Problem::new_with_rows(&pool.images, &pool.rows, &options.fit) {
            Ok(problem) => problem,
            Err(_) => {
                probes_bound = false;
                continue;
            }
        };
        let theta = family_theta.get(family_id).map(Vec::as_slice);
        let nuisances = pool_nuisances(&pool, &realization_states);
        let lambdas = family_lambdas
            .get(family_id)
            .copied()
            .unwrap_or(options.fit.initial_lambdas);
        let params = match fit::seed_look_only_params(
            &problem,
            &options.fit,
            Some(&result.look),
            pool.nominal_clip.unwrap_or(0.03),
            &pool.rows,
            theta,
            Some(&nuisances),
            &sigma_pairs(&contributors, &sigma),
        ) {
            Ok(params) => params,
            Err(_) => {
                probes_bound = false;
                continue;
            }
        };
        match fit::look_only_probes(
            &problem,
            &params,
            &lambdas,
            family.previous_support.as_ref(),
            &options.fit,
        ) {
            Ok((mut probes, density, output_space)) => {
                evaluations += 1;
                probes_bound &= apply_family_model_error(
                    &mut probes,
                    &pool,
                    &result.look,
                    &density,
                    output_space,
                    &options.fit,
                    result.clip_k,
                    family.previous_support.as_ref(),
                );
                final_family_publications
                    .insert(family_id.clone(), (probes, density, output_space));
            }
            Err(_) => probes_bound = false,
        }
    }

    let native_body_states = body_states.clone();
    let native_realization_states = realization_states.clone();
    let native_looks = look_map.clone();
    let native_results = family_results.clone();

    let recipe = has_recipe(&input.bodies);
    if recipe {
        let mut recipe_decrement: Option<f64> = Some(0.0);
        'recipe: for (component, members) in groups.iter().enumerate() {
            if crate::fit::fit_diag() {
                eprintln!(
                    "hier component {component} bodies {} recipe true",
                    members.len()
                );
            }
            let gauge = &gauges[component];
            for index in members {
                let delta_gauge =
                    delta_gauge_term(&input.bodies, members, *index, &body_states, gauge);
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
                    true,
                    &mut remaining,
                    delta_gauge.as_ref(),
                )?;
                evaluations += outcome.evaluations;
                if outcome.exhausted {
                    exhausted = true;
                    break 'recipe;
                }
                recipe_decrement = match (recipe_decrement, outcome.decrement) {
                    (Some(current), Some(value)) => Some(current.max(value)),
                    _ => None,
                };
            }
            if !gauge.anchored_delta {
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
                    options,
                };
                let mut work = TrialWork {
                    remaining: &mut remaining,
                    evaluations: &mut evaluations,
                };
                let _ = (&trial, &mut work);
            }
        }
        last_body_decrement = recipe_decrement;
    }
    if exhausted {
        converged = false;
    }
    {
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
            options,
        };
        let mut work = TrialWork {
            remaining: &mut remaining,
            evaluations: &mut evaluations,
        };
        let pinned = trial.apply_pins(&mut body_states, &mut work)?;
        let mut recentred = true;
        for component in 0..groups.len() {
            if !gauges[component].anchored_delta {
                let _ = (&trial, &mut work);
            }
        }
        if !pinned || !recentred {
            converged = false;
        }
    }

    let body_certificate = Some(certify_bodies(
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
        recipe,
        &mut remaining,
    ));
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

    let mut families = Vec::new();
    for family in &input.families {
        let family_id = &family.target.family;
        let Some(result) = native_results.get(family_id) else {
            continue;
        };
        let designated_body = family_designated(&input.bodies, &groups, &gauges, family_id);
        let pool = family_pool(
            family_id,
            None,
            &input.bodies,
            &state_indices,
            &native_body_states,
            &native_realization_states,
            false,
            true,
            designated_body.as_deref(),
            &firmware,
        );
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
        let (probes, density, output_space) = match final_family_publications.get(family_id) {
            Some((probes, density, output_space)) => {
                ((*probes).clone(), (*density).clone(), *output_space)
            }
            None => {
                let mut probes = match deferred_probes.get(family_id) {
                    Some(inputs) => {
                        inputs.compute(family.previous_support.as_ref(), &options.fit)?
                    }
                    None => result.probes.clone(),
                };
                clear_published_support(&mut probes);
                (probes, result.density.clone(), result.output_space)
            }
        };
        families.push(FamilyParameters {
            target: family.target.clone(),
            look: native_looks
                .get(family_id)
                .cloned()
                .unwrap_or_else(Look::colorimetric),
            firmware: family_firmware_offsets(family_id, &pool.firmware, &firmware),
            probes,
            density,
            clip_k: result.clip_k,
            output_space,
            provenance,
            pool: pool.images,
            groups: pool.groups,
            theta: result.theta.clone(),
            lambdas: result.lambdas,
        });
    }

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
                has_recipe(&input.bodies),
            ));
            state_index += 1;
        }
    }
    let diagnostics = diagnostics(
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
    let state = build_state(
        fingerprint,
        outer_iterations,
        input,
        &native_body_states,
        &native_realization_states,
        &body_states,
        &realization_states,
        recipe,
        &native_results,
        &firmware,
        &contributors,
        &sigma,
        last_body_decrement,
        certified_families,
        numerically_converged,
    );
    Ok(HierarchicalFit {
        families,
        bodies: bodies_out,
        realizations: realizations_out,
        components: gauges,
        diagnostics,
        state,
    })
}

/// Fit realization parameters against pinned family targets without moving them.
pub fn fit_realizations(input: &HierInput, options: &HierOptions) -> Result<RealizationFit> {
    validate(input)?;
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
            look: look.clone(),
        });
        look_map.insert(family.target.family.clone(), look.clone());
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
    let groups = components(&input.bodies);
    let bindings = gauge_bindings(
        &input.bodies,
        &groups,
        &options.gauges,
        &options.gauge_scopes,
    )?;
    let gauges: Vec<ComponentGauge> = bindings
        .iter()
        .map(|binding| binding.gauge.clone())
        .collect();
    let designated = designated_bodies(&input.bodies, &gauges);
    let contributors = contributors_of(&input.bodies);
    let fingerprint = fingerprint(input, options);
    if let Some(state) = &options.resume
        && (state.generation != HierStateGeneration::CURRENT || state.fingerprint != fingerprint)
    {
        return Err(FitError::ResumeMismatch);
    }
    let mut body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
    let mut realization_states: Vec<RealizationState> = input
        .bodies
        .iter()
        .flat_map(|body| {
            body.realizations.iter().map(|realization| {
                let clip = look_map
                    .get(&realization.target.family)
                    .map_or(0.03, |look| look.clip.k);
                RealizationState::initial(realization, clip)
            })
        })
        .collect();
    let mut sigma = initial_sigma(&contributors, &options.shared_sigma);
    let mut firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]> =
        options.firmware.iter().cloned().collect();
    let mut family_theta = BTreeMap::new();
    let mut family_lambdas = BTreeMap::new();
    let mut family_final_state = BTreeMap::new();
    let mut completed_outer = 0usize;
    let mut last_body_decrement = None;
    if let Some(state) = &options.resume {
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
    apply_body_pin(input, options, &mut body_states)?;
    let mut outer_iterations = completed_outer;
    let mut converged = false;
    let mut exhausted = false;
    let mut evaluations = 0usize;
    let mut remaining = options.fit.sweep_budget;
    let invocation_end = completed_outer + options.outer_iterations.max(1);
    for iteration in completed_outer..invocation_end {
        outer_iterations = iteration + 1;
        if !options.body_pin.fixed() {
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
        let mut body_decrement: Option<f64> = Some(0.0);
        let mut body_plateau = true;
        for (component, members) in groups.iter().enumerate() {
            let gauge = &gauges[component];
            for index in members {
                let delta_gauge =
                    delta_gauge_term(&input.bodies, members, *index, &body_states, gauge);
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
                    &mut remaining,
                    delta_gauge.as_ref(),
                )?;
                evaluations += outcome.evaluations;
                body_plateau &= outcome.plateau;
                if outcome.exhausted {
                    exhausted = true;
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
        last_body_decrement = body_decrement;
        if exhausted {
            break;
        }
        if remaining <= 0.0 {
            exhausted = true;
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
        if change < 1e-5 && body_plateau {
            converged = true;
            break;
        }
    }
    if outer_iterations == completed_outer {
        converged = options.resume.as_ref().is_some_and(|state| state.converged);
    }
    if !options.body_pin.fixed() {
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
            options,
        };
        let mut work = TrialWork {
            remaining: &mut remaining,
            evaluations: &mut evaluations,
        };
        if !trial.apply_pins(&mut body_states, &mut work)? {
            converged = false;
        }
    }
    let native_body_certificate = Some(certify_bodies(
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
        false,
        &mut remaining,
    ));
    let native_body_certified =
        native_body_certificate.is_some_and(|report| report.certificate.is_certified_stationary());
    let native_body_states = body_states.clone();
    let native_realization_states = realization_states.clone();
    let recipe = has_recipe(&input.bodies);
    if recipe {
        let mut recipe_decrement: Option<f64> = Some(0.0);
        'recipe: for (component, members) in groups.iter().enumerate() {
            let gauge = &gauges[component];
            for index in members {
                let delta_gauge =
                    delta_gauge_term(&input.bodies, members, *index, &body_states, gauge);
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
                    true,
                    &mut remaining,
                    delta_gauge.as_ref(),
                )?;
                evaluations += outcome.evaluations;
                if outcome.exhausted {
                    exhausted = true;
                    break 'recipe;
                }
                recipe_decrement = match (recipe_decrement, outcome.decrement) {
                    (Some(current), Some(value)) => Some(current.max(value)),
                    _ => None,
                };
            }
        }
        last_body_decrement = recipe_decrement;
    }
    if exhausted {
        converged = false;
    }
    if !options.body_pin.fixed() {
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
            options,
        };
        let mut work = TrialWork {
            remaining: &mut remaining,
            evaluations: &mut evaluations,
        };
        if !trial.apply_pins(&mut body_states, &mut work)? {
            converged = false;
        }
    }
    let body_certificate = Some(certify_bodies(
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
        recipe,
        &mut remaining,
    ));
    let published_body_certified =
        body_certificate.is_some_and(|report| report.certificate.is_certified_stationary());
    if let Some(bounds) = body_certificate.and_then(|report| report.bounds) {
        last_body_decrement = Some(bounds.upper.get());
    }
    let certified_body = native_body_certified && published_body_certified;
    let numerically_converged = converged && certified_body;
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
                has_recipe(&input.bodies),
            ));
            state_index += 1;
        }
    }
    let diagnostics = diagnostics(
        evaluations,
        outer_iterations,
        &contributors,
        &sigma,
        numerically_converged,
        Certificates {
            family: None,
            body: body_certificate,
            native_body: native_body_certificate,
            body_decrement: last_body_decrement,
        },
        false,
    );
    let state = build_state(
        fingerprint,
        outer_iterations,
        input,
        &native_body_states,
        &native_realization_states,
        &body_states,
        &realization_states,
        recipe,
        &BTreeMap::new(),
        &firmware,
        &contributors,
        &sigma,
        last_body_decrement,
        true,
        numerically_converged,
    );
    Ok(RealizationFit {
        families: pinned,
        bodies: bodies_out,
        realizations: realizations_out,
        gauges: bindings,
        diagnostics,
        state,
    })
}

#[cfg(test)]
mod review_tests {
    use super::*;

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
            response: Vec::new(),
            total: 10,
            offset: 0,
        };
        let mut state = RealizationState {
            clip: 0.03,
            nuisances: vec![[0.0; 3]; 2],
            response: None,
            coefficients: Vec::new(),
            damping: 1e-3,
        };
        let mut step = vec![0.0_f64; 4];
        step[1] = 1.0;
        apply_local_step(&layout, &mut state, &step, 1.0);
        assert!((state.nuisances[1][0] - 1.0).abs() < 1e-12);
        assert_eq!(state.nuisances[0][0], 0.0);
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
            response: Vec::new(),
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
            response: Vec::new(),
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
        .expect("shifted samples");
    }

    fn append_black_rows(image: &mut FitImage, count: usize) {
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        for _ in 0..count {
            in_rgb.push([1.0e-6, 1.04e-6, 1.04e-6]);
            out_rgb.push([0.0, 0.0, 0.0]);
            density.push(1.0);
            flags.push(SampleFlags::NONE);
        }
        header.n = in_rgb.len() as u32;
        image.samples =
            SampleSet::new(header, in_rgb, out_rgb, density, flags).expect("fixture samples");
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
                mode: FamilyMode::Fit { initial: None },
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
            .find(|(candidate, _)| candidate == id)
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
        let groups = components(&input.bodies);
        let gauges: Vec<ComponentGauge> = gauge_bindings(&input.bodies, &groups, &[], &[])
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
        let sigma = initial_sigma(&contributors, &[]);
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
            options,
        }
    }

    #[test]
    fn a_firmware_offset_inside_the_domain_is_accepted() {
        let (input, shifted) = fixture(0, 0);
        let fit = fit_hierarchical(&input, &options()).expect("the component fit completes");
        let offset = published(&fit, &shifted);
        assert!(
            offset[0] < -0.005 && offset[0] > TONE_SHIFT,
            "the estimated tone offset must be kept, got {offset:?}"
        );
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
                &mut remaining,
                None,
            )
            .expect("body fit");
            if outcome.plateau {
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
        );
        assert!(
            report.certificate.is_certified_stationary(),
            "the gauge-constrained body certificate is not stationary: {:?}",
            report.certificate
        );
        assert!(
            fixture.body_states[0]
                .delta
                .params()
                .iter()
                .all(|value| value.abs() < 1e-12),
            "the one-body Delta is not at the gauge"
        );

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
            true,
            &options,
            false,
            false,
        )
        .expect("unconstrained body objective");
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
        .expect("unconstrained body pass");
        let layouts: Vec<BodyLayout> = objective
            .blocks
            .iter()
            .map(|block| block.layout.clone())
            .collect();
        let (floors_shared, floors_local) = body_floors(&objective, &precision, &options, None);
        assert!(
            !passes.iter().any(|pass| pass.infeasible),
            "the unconstrained pass must stay feasible"
        );
        let unconstrained = certify_body_pass(&passes, &layouts, &floors_shared, &floors_local);
        assert!(
            matches!(
                unconstrained.certificate,
                StationarityCertificate::CertifiedNonstationary { .. }
            ),
            "the unconstrained certificate at the gauge state must be nonstationary: {:?}",
            unconstrained.certificate
        );
    }

    #[test]
    fn a_one_body_keeps_non_gauge_mode_and_wb_priors() {
        let options = options();
        let mut fixture = fixture_parts(0, 0);
        let image = &mut fixture.input.bodies[0].realizations[0].images[0];
        image.image.exposure_mode = ExposureModeId(1);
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
        let wb_sd = options.fit.wb_prior_sd;
        let prior =
            0.5 * (0.5 * 0.5 / (mode_sd * mode_sd) + (0.3 * 0.3 + 0.2 * 0.2) / (wb_sd * wb_sd));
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
    fn a_generation_five_state_round_trips_and_resumes() {
        let data = crate::synth::multi_body(&crate::synth::MultiBodyConfig {
            seed: SEED,
            bodies: 1,
            images_per_body: 1,
            samples_per_image: 400,
            noise_ucs: 0.2,
            look_families: 1,
            ..crate::synth::MultiBodyConfig::default()
        });
        let input = data.body_data();
        let fit = fit_hierarchical(&input, &options()).expect("the component fit completes");
        let mut carried = fit.state.clone();
        if !carried
            .families
            .iter()
            .any(|family| family.final_state.is_some())
        {
            carried.families[0].final_state = Some(FinalStageState {
                trust_radius: crate::TrustRadius::checked(1.0),
                positive_trust_radius: None,
                gradient_reference: Some(1.0),
            });
        }
        let bytes = serde_json::to_vec(&carried).expect("state json");
        let state: HierState = serde_json::from_slice(&bytes).expect("state round trip");
        assert_eq!(state.generation, HierStateGeneration::CURRENT);
        assert_eq!(state.outer_iterations, carried.outer_iterations);
        assert_eq!(state.families.len(), carried.families.len());
        assert!(
            state
                .families
                .iter()
                .any(|family| family.final_state.is_some()),
            "the fixture must carry a real final-stage state"
        );
        for (before, after) in carried.families.iter().zip(&state.families) {
            assert_eq!(
                before.final_state, after.final_state,
                "the final-stage state did not survive the round trip"
            );
        }
        assert_eq!(serde_json::to_vec(&state).expect("state json"), bytes);
        let mut resumed_options = options();
        resumed_options.resume = Some(state);
        let resumed = fit_hierarchical(&input, &resumed_options).expect("resume");
        assert_eq!(resumed.state.generation, HierStateGeneration::CURRENT);
    }

    #[test]
    fn a_firmware_offset_that_leaves_the_domain_is_rejected() {
        let (input, shifted) = fixture(0, 24);
        set_firmware_estimate_override(vec![
            (shifted.clone(), [-0.05, 0.0]),
            (shifted.clone(), [-1.0, 0.0]),
            (shifted.clone(), [-1.0, 0.0]),
            (shifted.clone(), [-1.0, 0.0]),
        ]);
        let fit = fit_hierarchical(&input, &options()).expect("the component fit completes");
        assert!(
            fit.diagnostics.outer_iterations >= 2,
            "the outer loop must advance past the body seed"
        );
        let reported = published(&fit, &shifted);
        assert!(
            reported[0] > -0.2,
            "an infeasible offset must not be published, got {reported:?}"
        );
        assert!(
            reported[0].abs() < 0.3,
            "nothing outside the domain may be reported: {reported:?}"
        );
        for (key, offset) in &fit.state.firmware {
            assert_eq!(
                published(&fit, &key.firmware),
                *offset,
                "the resume state must agree with the reported offsets"
            );
        }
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
                &fixture.shifted,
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
                &fixture.shifted,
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

    fn firmware_feasible(
        fixture: &Fixture,
        pool: &FamilyPool<'_>,
        offset: [f64; FIRMWARE_PARAMETERS],
    ) -> bool {
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let scales = sigma_pairs(&fixture.contributors, &fixture.sigma);
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        firmware_offset_feasible(
            &base,
            &pool.images,
            &pool.rows,
            &pool.firmware,
            &fixture.shifted,
            offset,
            CLIP_K,
            &options().fit,
            &scales,
            &mut remaining,
            &mut evaluations,
        )
        .expect("feasibility check")
    }

    #[test]
    fn recipe_black_rows_reject_a_firmware_offset_that_native_rows_accept() {
        let recipe = fixture_parts(0, 24);
        let native = fixture_parts(0, 0);
        let recipe_pool = family_pool_of(&recipe, true);
        let native_pool = family_pool_of(&native, true);
        assert!(
            firmware_feasible(&native, &native_pool, [-1.0, 0.0]),
            "the native rows must stay inside the domain"
        );
        assert!(
            !firmware_feasible(&recipe, &recipe_pool, [-1.0, 0.0]),
            "the recipe black rows must leave the domain"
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

    fn append_bright_rows(image: &mut FitImage, count: usize) {
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        for _ in 0..count {
            in_rgb.push([0.98, 0.98, 0.98]);
            out_rgb.push([0.98, 0.98, 0.98]);
            density.push(1.0);
            flags.push(SampleFlags::NONE);
        }
        header.n = in_rgb.len() as u32;
        image.samples =
            SampleSet::new(header, in_rgb, out_rgb, density, flags).expect("bright samples");
    }

    /// Native rows in mode 0 and bright near-white recipe rows in mode 1.
    fn seam_parts() -> Fixture {
        let (mut input, shifted) = fixture(0, 0);
        let mut recipe = input.bodies[0].realizations[0].images[0].image.clone();
        recipe.intent = ImageIntent::Recipe;
        recipe.exposure_mode = ExposureModeId(1);
        append_bright_rows(&mut recipe, 24);
        input.bodies[0].realizations[0].images.push(HierImage {
            image: recipe,
            firmware: shifted.clone(),
            wb_mode: WbModeClass(0),
        });
        fixture_parts_from(input, shifted)
    }

    #[test]
    fn the_body_recipe_trial_rejects_a_state_that_leaves_the_recipe_rows() {
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let lifted = lifted_tone(&base, 20.0);
        let mut found = false;
        for c in [2.0, 3.0, 4.0, 5.0, 6.0, 8.0] {
            let mut fixture = seam_parts();
            let looks = look_map(&fixture, lifted.clone());
            let mut body_state = fixture.body_states[0].clone();
            body_state.xi.push((ExposureModeId(1), c));
            let states = fixture.realization_states.clone();
            set_body_final(Some((body_state, states)));
            let mut remaining = f64::MAX;
            let outcome = fit_body(
                &fixture.input.bodies[0],
                &fixture.state_indices[0],
                &mut fixture.realization_states,
                &mut fixture.body_states[0],
                &looks,
                &BTreeMap::new(),
                &fixture.gauges[0],
                true,
                false,
                &fixture.sigma,
                &fixture.contributors,
                &options(),
                false,
                &mut remaining,
                None,
            )
            .expect("body fit");
            eprintln!(
                "body recipe xi {c}: exhausted {} decrement {:?}",
                outcome.exhausted, outcome.decrement
            );
            if !outcome.exhausted && outcome.decrement.is_none() {
                found = true;
                break;
            }
        }
        set_body_final(None);
        assert!(
            found,
            "no injected body state leaves the bright recipe rows"
        );
        // The bright recipe rows the injected state used to push into the clip
        // shoulder are feasible now: under the colorimetric tone the same state is
        // not rejected by the recipe check.
        let mut fixture = seam_parts();
        let looks = look_map(&fixture, base);
        let mut body_state = fixture.body_states[0].clone();
        body_state.xi.push((ExposureModeId(1), 8.0));
        let states = fixture.realization_states.clone();
        set_body_final(Some((body_state, states)));
        let mut remaining = f64::MAX;
        let outcome = fit_body(
            &fixture.input.bodies[0],
            &fixture.state_indices[0],
            &mut fixture.realization_states,
            &mut fixture.body_states[0],
            &looks,
            &BTreeMap::new(),
            &fixture.gauges[0],
            true,
            false,
            &fixture.sigma,
            &fixture.contributors,
            &options(),
            false,
            &mut remaining,
            None,
        )
        .expect("body fit");
        set_body_final(None);
        assert!(
            outcome.exhausted || outcome.decrement.is_some(),
            "the deep clip shoulder must stay feasible"
        );
    }

    #[test]
    fn the_body_recipe_trial_keeps_a_state_inside_the_domain() {
        let mut fixture = seam_parts();
        let base = Look::colorimetric_spline().expect("colorimetric spline");
        let looks = look_map(&fixture, base);
        let mut body_state = fixture.body_states[0].clone();
        body_state.xi.push((ExposureModeId(1), 0.1));
        let states = fixture.realization_states.clone();
        set_body_final(Some((body_state, states)));
        let mut remaining = f64::MAX;
        let outcome = fit_body(
            &fixture.input.bodies[0],
            &fixture.state_indices[0],
            &mut fixture.realization_states,
            &mut fixture.body_states[0],
            &looks,
            &BTreeMap::new(),
            &fixture.gauges[0],
            true,
            false,
            &fixture.sigma,
            &fixture.contributors,
            &options(),
            false,
            &mut remaining,
            None,
        )
        .expect("body fit");
        set_body_final(None);
        assert!(!outcome.exhausted, "the feasible recipe state is kept");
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
}
