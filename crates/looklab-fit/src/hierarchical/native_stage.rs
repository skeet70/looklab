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

const FORMAT_VERSION: u8 = 7;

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
    #[serde(default)]
    pub holdout_measurements: super::HoldoutMeasurements,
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
                    pinned_look_exclusions: Vec::new(),
                }
            })
            .collect();
        (realizations, contributors, sigma)
    }
}
