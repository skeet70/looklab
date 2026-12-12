// SPDX-License-Identifier: AGPL-3.0-or-later
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use postcard::ser_flavors::Flavor;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    BodyState, ComponentGauge, ContributorId, Density, FIRMWARE_PARAMETERS, FamilyFirmwareId,
    FinalStageState, FitError, FitOptions, HeldOutEvidence, HierInput, HierOptions,
    HierarchicalFit, ImageIntent, Look, LookId, ProbeUncertainty, RealizationState, Result,
    RgbSpace, StageLambdas, StationarityReport, components, contributors_of, finish_recipe,
    gauge_bindings, initial_sigma, validate,
};
use crate::{
    TrustRadius,
    types::{FitImage, FitStage, ImageWeights},
};

const FORMAT_VERSION: u8 = 8;

/// Bitwise identity of the input to the native stages of a component fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NativeStageDigest(pub [u8; 32]);

/// Reusable state at the recipe-stage boundary of a successful component fit.
#[derive(Clone)]
pub struct NativeStageMemo {
    digest: NativeStageDigest,
    start: Arc<RecipeStart>,
}

impl fmt::Debug for NativeStageMemo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeStageMemo")
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl NativeStageMemo {
    pub(super) fn new(digest: NativeStageDigest, start: RecipeStart) -> Self {
        Self {
            digest,
            start: Arc::new(start),
        }
    }

    pub(super) fn bound_state(&self) -> (NativeStageDigest, &RecipeStart) {
        (self.digest, &self.start)
    }

    /// Postcard encodes the floating-point fields as little-endian IEEE 754 bits.
    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(&(FORMAT_VERSION, self.digest, self.start.as_ref()))
            .expect("native-stage state has an infallible binary representation")
    }

    pub(super) fn to_verified_bytes(&self) -> Result<Vec<u8>> {
        encode_verified(&(FORMAT_VERSION, self.digest, self.start.as_ref()))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let Some((&FORMAT_VERSION, payload)) = bytes.split_first() else {
            return Err(FitError::NativeStageMemo(
                "unknown format version".to_owned(),
            ));
        };
        let ((digest, start), trailing) =
            postcard::take_from_bytes::<(NativeStageDigest, RecipeStart)>(payload)
                .map_err(|error| FitError::NativeStageMemo(error.to_string()))?;
        if !trailing.is_empty() {
            return Err(FitError::NativeStageMemo("trailing data".to_owned()));
        }
        Ok(Self::new(digest, start))
    }
}

fn encode_verified(state: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = postcard::to_allocvec(state)
        .map_err(|error| FitError::NativeStageMemoWrite(error.to_string()))?;
    verify_bytes(&bytes)?;
    Ok(bytes)
}

fn verify_bytes(bytes: &[u8]) -> Result<()> {
    let decoded = NativeStageMemo::from_bytes(bytes)
        .map_err(|error| FitError::NativeStageMemoWrite(error.to_string()))?;
    postcard::serialize_with_flavor(
        &(FORMAT_VERSION, decoded.digest, decoded.start.as_ref()),
        VerifyWriter(bytes),
    )
    .map_err(|_| FitError::NativeStageMemoWrite("round-trip changed the encoded state".to_owned()))
}

struct VerifyWriter<'a>(&'a [u8]);

impl Flavor for VerifyWriter<'_> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        if let Some(remaining) = self.0.strip_prefix(bytes) {
            self.0 = remaining;
            Ok(())
        } else {
            Err(postcard::Error::SerializeBufferFull)
        }
    }

    fn finalize(self) -> postcard::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(postcard::Error::SerializeBufferFull)
        }
    }
}

// Published covariance JSON omits an absent band matrix.
pub(super) mod memo_response_covariance {
    use std::borrow::Cow;

    use looklab_model::file::{BandFactor, MissingResponseCovariance, ResponseCovarianceEstimate};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct MemoCovariance<'a> {
        matrix: Cow<'a, [f64]>,
        missing: Cow<'a, [MissingResponseCovariance]>,
        band_factor: BandFactor,
        band_matrix: Option<Cow<'a, [f64]>>,
    }

    pub(in crate::hierarchical) fn serialize<S: Serializer>(
        value: &Option<ResponseCovarianceEstimate>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|value| MemoCovariance {
                matrix: Cow::Borrowed(&value.matrix),
                missing: Cow::Borrowed(&value.missing),
                band_factor: value.band_factor,
                band_matrix: value.band_matrix.as_deref().map(Cow::Borrowed),
            })
            .serialize(serializer)
    }

    pub(in crate::hierarchical) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ResponseCovarianceEstimate>, D::Error> {
        Ok(
            Option::<MemoCovariance>::deserialize(deserializer)?.map(|value| {
                ResponseCovarianceEstimate {
                    matrix: value.matrix.into_owned(),
                    missing: value.missing.into_owned(),
                    band_factor: value.band_factor,
                    band_matrix: value.band_matrix.map(Cow::into_owned),
                }
            }),
        )
    }
}

/// Skip the native solve and probe binding when the memo's input identity matches.
pub fn fit_hierarchical_from_native_stage(
    input: &HierInput,
    options: &HierOptions,
    memo: &NativeStageMemo,
) -> Result<HierarchicalFit> {
    validate(input)?;
    let mut bound_options = options.clone();
    super::bind_firmware_references(input, &mut bound_options)?;
    let options = &bound_options;
    if options.resume.is_some()
        || memo.start.fixed_endpoint
        || native_stage_digest(input, options) != memo.digest
    {
        return Err(FitError::NativeStageMismatch);
    }
    let mut fit = finish_recipe(input, options, &memo.start, None)?;
    fit.native_stage = Some(memo.clone());
    Ok(fit)
}

pub fn native_stage_digest(input: &HierInput, options: &HierOptions) -> NativeStageDigest {
    let groups = components(&input.bodies, &options.fit);
    let bindings = gauge_bindings(
        &input.bodies,
        &groups,
        &options.gauges,
        &options.gauge_scopes,
        &options.fit,
    );
    let gauges = bindings.map(|bindings| {
        bindings
            .into_iter()
            .map(|binding| binding.gauge)
            .collect::<Vec<_>>()
    });
    digest_with_gauges(input, options, gauges.as_deref())
}

struct HashWriter<'a>(&'a mut Sha256);

impl Flavor for HashWriter<'_> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.0.update([byte]);
        Ok(())
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        self.0.update(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<()> {
        Ok(())
    }
}

fn hash(hash: &mut Sha256, value: &impl Serialize) {
    postcard::serialize_with_flavor(value, HashWriter(hash))
        .expect("native-stage inputs have an infallible binary representation");
}

fn weights<'a>(
    image: &'a FitImage,
    override_: Option<&'a ImageWeights>,
) -> (f64, Option<&'a [f32]>) {
    override_.map_or_else(
        || (image.trust_weight, image.sample_trust.as_deref()),
        |weights| (weights.trust_weight, weights.sample_trust.as_deref()),
    )
}

fn hash_resume(digest: &mut Sha256, resume: Option<&super::HierState>) {
    hash(digest, &resume.is_some());
    let Some(resume) = resume else { return };
    hash(
        digest,
        &(
            resume.generation,
            resume.fingerprint,
            resume.outer_iterations,
            &resume.bodies,
            &resume.realizations,
            &resume.firmware,
            &resume.sigma,
            resume.body_decrement,
            resume.families.len(),
            resume.joint.len(),
        ),
    );
    for family in &resume.families {
        hash(
            digest,
            &(
                &family.target,
                &family.theta,
                family.lambdas,
                family.final_state.map(NativeFinalStage::from),
            ),
        );
    }
    for &state in &resume.joint {
        hash(digest, &NativeFinalStage::from(state));
    }
}

pub(super) fn digest_with_gauges(
    input: &HierInput,
    options: &HierOptions,
    gauges: Result<&[ComponentGauge], &FitError>,
) -> NativeStageDigest {
    let mut digest = Sha256::new();
    digest.update(b"looklab/native-stage\x08");
    let fit = FitOptions {
        recipe_sweeps: 0,
        ..options.fit
    };
    let native_captures: BTreeSet<_> = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .flat_map(|realization| &realization.images)
        .filter(|tag| tag.image.intent == ImageIntent::Native)
        .chain(
            options
                .reserved_holdouts
                .iter()
                .flat_map(|reserved| &reserved.images),
        )
        .filter_map(|tag| tag.image.capture_id)
        .collect();
    let mut capture_pins: Vec<_> = options
        .pinned_captures
        .iter()
        .filter(|pin| native_captures.contains(&pin.id))
        .collect();
    capture_pins.sort_by_key(|pin| pin.id);
    hash(
        &mut digest,
        &(
            fit,
            options.outer_iterations,
            options.body_iterations,
            options.firmware_prior_sd,
            options.anchor,
            &options.body_pin,
            &options.firmware,
            &capture_pins,
            options.pinned_origin_sd,
        ),
    );
    hash(&mut digest, &options.local_firmware);
    hash(
        &mut digest,
        &super::resolved_firmware_references(input, &options.firmware_references)
            .unwrap_or_else(|_| options.firmware_references.clone()),
    );
    let effective_gauges = if options.body_pin.fixed() {
        options.capture_gauges.clone()
    } else if let Ok(gauges) = gauges {
        super::scoped::resolved_capture_gauges(input, gauges, &options.capture_gauges, &options.fit)
    } else {
        options.capture_gauges.clone()
    };
    hash(&mut digest, &effective_gauges);
    hash_resume(&mut digest, options.resume.as_ref());
    match gauges {
        Ok(gauges) => hash(&mut digest, &(true, gauges)),
        Err(_) => hash(
            &mut digest,
            &(false, &options.gauges, &options.gauge_scopes),
        ),
    }
    hash(&mut digest, &input.families.len());
    for family in &input.families {
        let pin = match &family.mode {
            super::FamilyMode::Fit => None,
            super::FamilyMode::Pinned(look) => Some(look.as_ref()),
        };
        hash(
            &mut digest,
            &(&family.target, pin, &family.previous_support),
        );
    }
    hash(&mut digest, &input.bodies.len());
    for body in &input.bodies {
        hash(
            &mut digest,
            &(
                &body.id,
                &body.transform,
                body.default_mode,
                body.default_wb_mode,
                &body.charts,
                &body.warm,
                body.realizations.len(),
            ),
        );
        for realization in &body.realizations {
            let native = super::native_images(realization);
            let response = super::evidence_response(realization, None, &native);
            hash(
                &mut digest,
                &(
                    &realization.id,
                    &realization.target,
                    response,
                    &realization.warm,
                    native.len(),
                ),
            );
            if realization.warm.is_some() || options.resume.is_some() {
                hash(&mut digest, &(realization.images.len(), &native));
            }
            for index in native {
                hash_native_image(&mut digest, &realization.images[index]);
            }
        }
    }
    hash_reserved(&mut digest, &options.reserved_holdouts);
    if options.resume.is_some() {
        hash(&mut digest, &contributors_of(&input.bodies));
    }
    NativeStageDigest(digest.finalize().into())
}

pub(super) fn reserved_digest(reserved: &[super::ReservedRealization]) -> [u8; 32] {
    let mut digest = Sha256::new();
    hash_reserved(&mut digest, reserved);
    digest.finalize().into()
}

fn hash_reserved(digest: &mut Sha256, reserved: &[super::ReservedRealization]) {
    hash(digest, &reserved.len());
    for realization in reserved {
        hash(
            digest,
            &(
                &realization.realization,
                &realization.units,
                realization.images.len(),
            ),
        );
        for tag in &realization.images {
            hash_native_image(digest, tag);
        }
    }
}

fn hash_native_image(digest: &mut Sha256, tag: &super::HierImage) {
    let image = &tag.image;
    hash(
        digest,
        &(
            &tag.firmware,
            tag.wb_mode,
            image.transform,
            image.exposure_hint,
            weights(image, image.stage_weights.body(FitStage::Native)),
            weights(image, image.stage_weights.look()),
            (image.exposure_mode, image.nominal_mode_offset),
            image.contributor,
            image.capture_id,
            image.holdout_group,
            &image.settings,
            &image.setting_source,
            image.samples.header(),
            image.samples.in_rgb(),
            image.samples.out_rgb(),
            image.samples.density_w(),
        ),
    );
    for flag in image.samples.flags() {
        digest.update([flag.bits()]);
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FamilyPublication {
    pub probes: ProbeUncertainty,
    #[serde(default)]
    pub probe_covariance_absence: Option<super::ProbeCovarianceAbsence>,
    pub density: Density,
    pub output_space: RgbSpace,
    pub held_out: HeldOutEvidence,
    #[serde(with = "memo_holdout")]
    pub holdout_measurements: super::HoldoutMeasurements,
}

// Published holdout JSON omits an empty control exclusion list.
mod memo_holdout {
    use std::borrow::Cow;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::hierarchical::{HoldoutMeasurements, TransferCalibration, TransferMeasurement};
    use crate::model_error::{
        BodyHoldoutEvidence, FoldControlExclusion, HoldoutDiscrepancy, ModelErrorField,
    };

    #[derive(Serialize, Deserialize)]
    struct MemoField<'a> {
        post: Cow<'a, [[[f64; 3]; 3]]>,
        evidence: Cow<'a, [bool]>,
        held_out_mean_rms: Cow<'a, [f64]>,
        bodies: Cow<'a, [usize]>,
        repeats: Cow<'a, [usize]>,
        control_exclusions: Cow<'a, [FoldControlExclusion]>,
    }

    #[derive(Serialize, Deserialize)]
    struct MemoDiscrepancy<'a> {
        field: MemoField<'a>,
        bodies: Cow<'a, [BodyHoldoutEvidence]>,
    }

    impl<'a> From<&'a HoldoutDiscrepancy> for MemoDiscrepancy<'a> {
        fn from(value: &'a HoldoutDiscrepancy) -> Self {
            let field = &value.field;
            Self {
                field: MemoField {
                    post: Cow::Borrowed(&field.post),
                    evidence: Cow::Borrowed(&field.evidence),
                    held_out_mean_rms: Cow::Borrowed(&field.held_out_mean_rms),
                    bodies: Cow::Borrowed(&field.bodies),
                    repeats: Cow::Borrowed(&field.repeats),
                    control_exclusions: Cow::Borrowed(&field.control_exclusions),
                },
                bodies: Cow::Borrowed(&value.bodies),
            }
        }
    }

    impl From<MemoDiscrepancy<'_>> for HoldoutDiscrepancy {
        fn from(value: MemoDiscrepancy<'_>) -> Self {
            let field = value.field;
            Self {
                field: ModelErrorField {
                    post: field.post.into_owned(),
                    evidence: field.evidence.into_owned(),
                    held_out_mean_rms: field.held_out_mean_rms.into_owned(),
                    bodies: field.bodies.into_owned(),
                    repeats: field.repeats.into_owned(),
                    control_exclusions: field.control_exclusions.into_owned(),
                },
                bodies: value.bodies.into_owned(),
            }
        }
    }

    type MemoMeasurements<'a> = (
        Option<MemoDiscrepancy<'a>>,
        Option<(MemoDiscrepancy<'a>, TransferCalibration)>,
    );

    pub(super) fn serialize<S: Serializer>(
        value: &HoldoutMeasurements,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let measurements: MemoMeasurements<'_> = (
            value.cohort.as_ref().map(Into::into),
            value
                .transfer
                .as_ref()
                .map(|transfer| ((&transfer.discrepancy).into(), transfer.calibration)),
        );
        measurements.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<HoldoutMeasurements, D::Error> {
        let (cohort, transfer) = MemoMeasurements::deserialize(deserializer)?;
        Ok(HoldoutMeasurements {
            cohort: cohort.map(Into::into),
            transfer: transfer.map(|(discrepancy, calibration)| TransferMeasurement {
                discrepancy: discrepancy.into(),
                calibration,
            }),
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct NativeFamily {
    pub theta: Vec<f64>,
    pub lambdas: StageLambdas,
    pub final_state: Option<NativeFinalStage>,
    pub clip_k: f64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct NativeFinalStage(Option<TrustRadius>, Option<TrustRadius>, Option<f64>);

impl From<FinalStageState> for NativeFinalStage {
    fn from(state: FinalStageState) -> Self {
        Self(
            state.trust_radius,
            state.positive_trust_radius,
            state.gradient_reference,
        )
    }
}

impl From<NativeFinalStage> for FinalStageState {
    fn from(state: NativeFinalStage) -> Self {
        Self {
            trust_radius: state.0,
            positive_trust_radius: state.1,
            gradient_reference: state.2,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct RecipeStart {
    pub state_indices: Vec<Vec<usize>>,
    pub groups: Vec<Vec<usize>>,
    pub gauges: Vec<ComponentGauge>,
    pub designated: Vec<bool>,
    pub body_states: Vec<BodyState>,
    pub realization_states: Vec<RealizationState>,
    pub captures: Vec<crate::CaptureNuisance>,
    pub sigma: BTreeMap<ContributorId, f64>,
    pub estimated_noise: BTreeSet<ContributorId>,
    pub firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]>,
    pub native_families: BTreeMap<LookId, NativeFamily>,
    pub publications: BTreeMap<LookId, FamilyPublication>,
    pub look_map: BTreeMap<LookId, Look>,
    pub completed_outer: usize,
    pub last_body_decrement: Option<f64>,
    pub evaluations: usize,
    pub remaining: f64,
    pub outer_iterations: usize,
    pub exhausted: bool,
    pub last_change: f64,
    pub last_body_plateau: bool,
    pub joint_certificate: Option<StationarityReport>,
    pub joint_converged: bool,
    pub joint_states: Vec<NativeFinalStage>,
    pub fixed_endpoint: bool,
    pub probes_bound: bool,
    pub held_out_refit_failed: bool,
}

// Cold recipe slots start at zero nuisances and the initial contributor scale.
pub(super) fn pack_rows(
    input: &HierInput,
    mut realizations: Vec<RealizationState>,
    contributors: Vec<ContributorId>,
    sigma: Vec<f64>,
    compact: bool,
    options: &FitOptions,
) -> (Vec<RealizationState>, BTreeMap<ContributorId, f64>) {
    let mut sigma: BTreeMap<_, _> = contributors.into_iter().zip(sigma).collect();
    if compact {
        let mut native_contributors = BTreeSet::new();
        for (realization, state) in input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .zip(&mut realizations)
        {
            let mut slot = 0;
            state.nuisances.retain(|_| {
                let tag = &realization.images[slot];
                let image = &tag.image;
                slot += 1;
                let native = super::scoped::has_native_mass(tag, options);
                if native {
                    native_contributors.insert(image.contributor);
                }
                native || realization.warm.is_some()
            });
        }
        sigma.retain(|id, _| native_contributors.contains(id));
    }
    (realizations, sigma)
}

impl RecipeStart {
    pub(super) fn unpack_rows(
        &self,
        input: &HierInput,
        options: &HierOptions,
    ) -> (Vec<RealizationState>, Vec<ContributorId>, Vec<f64>) {
        let contributors = contributors_of(&input.bodies);
        let mut sigma = initial_sigma(&contributors);
        for (id, value) in contributors.iter().zip(&mut sigma) {
            if let Some(log_scale) = self.sigma.get(id) {
                *value = *log_scale;
            }
        }
        let compact = !self.fixed_endpoint && options.resume.is_none();
        let realizations = input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .zip(&self.realization_states)
            .map(|(realization, state)| {
                if !compact
                    || realization.warm.is_some()
                    || state.nuisances.len() == realization.images.len()
                {
                    return state.clone();
                }
                let mut native = state.nuisances.iter().copied();
                let nuisances = realization
                    .images
                    .iter()
                    .map(|tag| {
                        if super::scoped::has_native_mass(tag, &options.fit) {
                            native.next().expect("native image layout matched")
                        } else if tag.image.intent == ImageIntent::Native {
                            [tag.image.exposure_hint.clamp(-8.0, 8.0), 0.0, 0.0]
                        } else {
                            [0.0; 3]
                        }
                    })
                    .collect();
                RealizationState {
                    nuisances,
                    clip: state.clip,
                    response: state.response.clone(),
                    response_covariance: state.response_covariance.clone(),
                    coefficients: state.coefficients.clone(),
                    damping: state.damping,
                    local_firmware: None,
                    pinned_look_exclusions: Vec::new(),
                }
            })
            .collect();
        (realizations, contributors, sigma)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PinnedLookEligibility;
    use crate::gauge::WbModeClass;
    use crate::model_error::{
        BodyHoldoutEvidence, FoldControlExclusion, FoldControlExclusionReason, HoldoutDiscrepancy,
        ModelErrorField, SingletonHoldoutPoint, UnsupportedHoldout,
    };
    use crate::types::{ExposureModeId, ProbeEstimate};
    use looklab_color::ucs::Ucs;
    use looklab_model::file::{
        BandFactor, ExposureOriginSd, MissingResponseCovariance, ResponseCovarianceAbsence,
        ResponseCovarianceEstimate,
    };
    use looklab_model::realization::{
        Affect, ControlResponse, ControlResponseModel, ControlSupport, ControlValue,
        ControlValueEvidence, Delta, EvidenceKind, ExposureEffect, ExposureStep, Interaction,
        LayerDelta, LayerKind, ModeOffset, ResponseComponent, ResponseParamId, Support,
        ValueResponse, WbControlResponse, WbEffect, WbValueResponse,
    };
    use looklab_schema::{
        BodyId, BodyRealizationId, CertificateOrigin, CertificateWork, ControlEpochId, ControlKey,
        Nats, SimKey, StationarityBounds, StationarityCertificate,
    };

    fn response_model() -> ControlResponseModel {
        let control = ControlKey::new("color").unwrap();
        let value = ControlValue::Step(1);
        let default = ControlValue::Step(0);
        let delta = Delta {
            layers: vec![LayerDelta {
                layer: LayerKind::Chroma,
                entries: vec![(1, 0.125)],
            }],
        };
        ControlResponseModel {
            body: BodyId::new("fujifilm/x-t5").unwrap(),
            epoch: 1,
            base_sim: SimKey::new("provia").unwrap(),
            version: 1,
            controls: vec![ControlResponse {
                key: control.clone(),
                default: default.clone(),
                affects: vec![Affect::Chroma],
                values: vec![ValueResponse {
                    value: value.clone(),
                    delta: delta.clone(),
                }],
            }],
            interactions: vec![Interaction {
                first: (control.clone(), value.clone()),
                second: (ControlKey::new("sharpness").unwrap(), value.clone()),
                delta,
            }],
            wb: WbEffect {
                controls: vec![WbControlResponse {
                    key: control.clone(),
                    default: default.clone(),
                    values: vec![WbValueResponse {
                        value: value.clone(),
                        log_gain: [0.125, 0.25],
                    }],
                }],
                omega: [0.25, 0.5],
            },
            exposure: ExposureEffect {
                modes: vec![ModeOffset {
                    control: control.clone(),
                    value: value.clone(),
                    ev: -0.125,
                }],
                steps: vec![ExposureStep {
                    key: control.clone(),
                    default: 0,
                    ev_per_step: 0.25,
                }],
            },
            support: Support {
                controls: vec![ControlSupport {
                    key: control,
                    default,
                    observed: vec![value.clone()],
                    evidence: vec![ControlValueEvidence {
                        value,
                        kind: EvidenceKind::Pinned,
                    }],
                }],
            },
        }
    }

    fn response_covariance(present: bool) -> ResponseCovarianceEstimate {
        ResponseCovarianceEstimate {
            matrix: vec![1.0],
            missing: vec![MissingResponseCovariance {
                parameter: ResponseParamId {
                    control: ControlKey::new("color").unwrap(),
                    value: ControlValue::Step(1),
                    component: ResponseComponent::Chroma,
                    feature: 1,
                },
                reason: ResponseCovarianceAbsence::InsufficientClusters,
            }],
            band_factor: BandFactor::new(2.0).unwrap(),
            band_matrix: present.then(|| vec![2.0]),
        }
    }

    fn probe(present: bool) -> ProbeEstimate {
        ProbeEstimate {
            id_hint: 1,
            uncertainty_method: Default::default(),
            calibration_covariance: Default::default(),
            fit_covariance: Default::default(),
            band_factor: BandFactor::new(2.0).unwrap(),
            sampling_covariance: Default::default(),
            post_covariance_state: Default::default(),
            ucs: Ucs::new(50.0, 0.0, 0.0),
            covariance: [[0.25; 3]; 3],
            prior_covariance: present.then_some([[0.5; 3]; 3]),
            sigma_de: 0.25,
            post_ucs: Ucs::new(50.0, 0.5, 0.0),
            post_covariance: [[0.125; 3]; 3],
            model_error: Default::default(),
            post_sigma_de: 0.125,
            bias_de: 0.5,
            pre_clip_reliable: true,
            gamut_edge: false,
            density: 1.0,
            supported_sigma: true,
            supported_density: true,
            supported_clusters: true,
            supported_bias: true,
            supported_evidence: true,
            supported: true,
            support_withheld: false,
            clusters: 5,
        }
    }

    #[test]
    fn memo_roundtrips_holdout_measurements() {
        use super::super::{
            FirmwareId, HoldoutMeasurements, ProbeCovarianceAbsence, TransferCalibration,
            TransferMeasurement,
        };
        for excluded in [false, true] {
            let mut field = ModelErrorField::empty();
            if excluded {
                field.control_exclusions.push(FoldControlExclusion {
                    fold: 1,
                    control: ControlKey::new("color").unwrap(),
                    reason: FoldControlExclusionReason::NoReferenceCapture,
                    excluded_captures: 2,
                });
            }
            let published = serde_json::to_value(&field).unwrap();
            assert_eq!(published.get("control_exclusions").is_some(), excluded);
            let discrepancy = HoldoutDiscrepancy {
                field,
                bodies: vec![BodyHoldoutEvidence {
                    body: BodyId::new("fujifilm/x-t5").unwrap(),
                    reserved_units: 1,
                    captures: 2,
                    supported_cells: 3,
                    single_capture_cells: 1,
                    singleton_points: vec![SingletonHoldoutPoint {
                        post_index: 1,
                        residual_mean: [0.125, -0.25, 0.5],
                    }],
                    unsupported: excluded.then_some(UnsupportedHoldout::OneHeldOutCapture),
                }],
            };
            let family = LookId::new("provia").unwrap();
            let body = BodyId::new("fujifilm/x-t5").unwrap();
            let final_state = NativeFinalStage(
                excluded.then(|| TrustRadius::checked(0.25).unwrap()),
                excluded.then(|| TrustRadius::checked(0.5).unwrap()),
                excluded.then_some(0.125),
            );
            let covariance = response_covariance(excluded);
            let published = serde_json::to_value(&covariance).unwrap();
            assert_eq!(published.get("band_matrix").is_some(), excluded);
            let publication = FamilyPublication {
                probes: ProbeUncertainty {
                    exposure_origin_sd: excluded.then(|| ExposureOriginSd::checked(0.125).unwrap()),
                    probes: vec![probe(excluded)],
                    ids: vec![looklab_model::probes::v1().probes[0].id.clone()],
                    supported_fraction: 0.5,
                },
                probe_covariance_absence: excluded
                    .then_some(ProbeCovarianceAbsence::MultiFamilyComponent),
                density: Density {
                    s_bins: 1,
                    hue_bins: 1,
                    c_bins: 1,
                    counts: vec![1.0],
                    total: 1.0,
                    floor: 0.125,
                },
                output_space: RgbSpace::Srgb,
                held_out: HeldOutEvidence::Applied,
                holdout_measurements: HoldoutMeasurements {
                    cohort: Some(discrepancy.clone()),
                    transfer: Some(TransferMeasurement {
                        discrepancy: discrepancy.clone(),
                        calibration: TransferCalibration::CohortPinned,
                    }),
                },
            };
            let absent_family = LookId::new("classic-negative").unwrap();
            let absent_publication = FamilyPublication {
                holdout_measurements: HoldoutMeasurements::default(),
                ..publication.clone()
            };
            let mut memo = NativeStageMemo::new(
                NativeStageDigest([13; 32]),
                RecipeStart {
                    state_indices: vec![vec![0]],
                    groups: vec![vec![0]],
                    gauges: vec![ComponentGauge {
                        designated: looklab_body::BodyId::new(body.as_str()).unwrap(),
                        exposure_mode: ExposureModeId(1),
                        wb_mode: WbModeClass(1),
                        anchored_delta: true,
                    }],
                    designated: vec![true],
                    body_states: vec![BodyState {
                        delta: looklab_body::Delta6::new([0.125; 6]).unwrap(),
                        xi: vec![(ExposureModeId(1), 0.25)],
                        omega: vec![(WbModeClass(1), [0.125, -0.25])],
                    }],
                    realization_states: vec![
                        RealizationState {
                            clip: 0.5,
                            nuisances: vec![[0.125, -0.25, 0.5]],
                            response: Some(response_model()),
                            response_covariance: Some(covariance.clone()),
                            coefficients: vec![0.25],
                            damping: 0.125,
                            local_firmware: None,
                            pinned_look_exclusions: vec![Some(PinnedLookEligibility::new(
                                0,
                                2,
                                vec![1],
                                true,
                                [0.0; 3],
                            ))],
                        },
                        RealizationState {
                            clip: 0.5,
                            nuisances: Vec::new(),
                            response: None,
                            response_covariance: None,
                            coefficients: Vec::new(),
                            damping: 0.125,
                            local_firmware: None,
                            pinned_look_exclusions: Vec::new(),
                        },
                    ],
                    captures: vec![crate::CaptureNuisance {
                        id: crate::CaptureId::Image([1; 16]),
                        exposure: 0.125,
                        wb_log_r: 0.25,
                        wb_log_b: 0.5,
                        covariance: [[0.125; 3]; 3],
                    }],
                    sigma: BTreeMap::from([(ContributorId(1), 0.125)]),
                    estimated_noise: BTreeSet::from([ContributorId(1)]),
                    firmware: BTreeMap::from([(
                        FamilyFirmwareId {
                            family: family.clone(),
                            realization: BodyRealizationId {
                                body: body.clone(),
                                epoch: ControlEpochId::new(1),
                                native_sim: SimKey::new("provia").unwrap(),
                            },
                            firmware: FirmwareId::new(body.clone(), ControlEpochId::new(1), "1.0")
                                .unwrap(),
                        },
                        [0.125; FIRMWARE_PARAMETERS],
                    )]),
                    native_families: BTreeMap::from([(
                        family.clone(),
                        NativeFamily {
                            theta: vec![0.125],
                            lambdas: StageLambdas::default(),
                            final_state: excluded.then_some(final_state),
                            clip_k: 0.5,
                        },
                    )]),
                    publications: BTreeMap::from([
                        (family.clone(), publication),
                        (absent_family.clone(), absent_publication),
                    ]),
                    look_map: BTreeMap::from([(
                        family.clone(),
                        Look::colorimetric_spline().unwrap(),
                    )]),
                    completed_outer: 1,
                    last_body_decrement: excluded.then_some(0.125),
                    evaluations: 2,
                    remaining: 3.5,
                    outer_iterations: 4,
                    exhausted: false,
                    last_change: 0.25,
                    last_body_plateau: false,
                    joint_certificate: excluded.then(|| StationarityReport {
                        origin: CertificateOrigin::FinalStage,
                        certificate: StationarityCertificate::CertifiedStationary {
                            upper: Nats::ZERO,
                        },
                        work: Some(CertificateWork {
                            iterations: 1,
                            relative_residual: Some(0.125),
                            dim: 2,
                            residual_coordinates: 1,
                        }),
                        bounds: Some(StationarityBounds {
                            lower: Nats::ZERO,
                            upper: Nats::checked(0.0005).unwrap(),
                        }),
                    }),
                    joint_converged: false,
                    joint_states: vec![final_state],
                    fixed_endpoint: false,
                    probes_bound: true,
                    held_out_refit_failed: false,
                },
            );
            let bytes = memo.to_verified_bytes().unwrap();
            let decoded = NativeStageMemo::from_bytes(&bytes).unwrap();
            let actual = &decoded.start.publications[&family].holdout_measurements;
            let absent = &decoded.start.publications[&absent_family].holdout_measurements;
            assert!(absent.cohort.is_none() && absent.transfer.is_none());
            assert_eq!(actual.cohort.as_ref(), Some(&discrepancy));
            assert_eq!(actual.transfer.as_ref().unwrap().discrepancy, discrepancy);
            assert_eq!(
                decoded.start.realization_states[0]
                    .response_covariance
                    .as_ref(),
                Some(&covariance)
            );
            assert_eq!(
                decoded.start.realization_states[0].response,
                Some(response_model())
            );
            assert!(
                decoded.start.realization_states[0]
                    .pinned_look_exclusions
                    .is_empty()
            );
            assert_eq!(decoded.to_bytes(), bytes);
            let start = Arc::get_mut(&mut memo.start).unwrap();
            let mut report = StationarityReport {
                origin: CertificateOrigin::FinalStage,
                certificate: StationarityCertificate::CertifiedStationary { upper: Nats::ZERO },
                work: Some(CertificateWork {
                    iterations: 1,
                    relative_residual: None,
                    dim: 2,
                    residual_coordinates: 1,
                }),
                bounds: None,
            };
            start.joint_certificate = Some(report);
            let decoded = NativeStageMemo::from_bytes(&memo.to_verified_bytes().unwrap()).unwrap();
            assert_eq!(decoded.start.joint_certificate, Some(report));
            report.work = None;
            Arc::get_mut(&mut memo.start).unwrap().joint_certificate = Some(report);
            let decoded = NativeStageMemo::from_bytes(&memo.to_verified_bytes().unwrap()).unwrap();
            assert_eq!(decoded.start.joint_certificate, Some(report));
        }
    }

    #[test]
    fn endpoint_write_rejects_non_roundtripping_state() {
        let incomplete = (FORMAT_VERSION, NativeStageDigest([13; 32]));
        assert!(matches!(
            encode_verified(&incomplete),
            Err(FitError::NativeStageMemoWrite(_))
        ));
    }
}
