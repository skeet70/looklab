// SPDX-License-Identifier: AGPL-3.0-or-later
use std::borrow::Cow;

use crate::CalibrationPinError;
use looklab_body::Cov6;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CalibrationPin {
    pub bodies: Vec<BodyParameters>,
    pub gauge: ComponentGauge,
    pub log_sigma: BTreeMap<ContributorId, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joint_covariance: Option<CalibrationJointCovariance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeltaAxis {
    D0,
    D1,
    D2,
    D3,
    D4,
    D5,
}

impl DeltaAxis {
    pub(super) const ALL: [Self; 6] = [Self::D0, Self::D1, Self::D2, Self::D3, Self::D4, Self::D5];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WbAxis {
    Red,
    Blue,
}

impl WbAxis {
    pub(super) const ALL: [Self; 2] = [Self::Red, Self::Blue];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CaptureAxis {
    Exposure,
    WhiteBalance(WbAxis),
}

impl CaptureAxis {
    pub(super) const ALL: [Self; 3] = [
        Self::Exposure,
        Self::WhiteBalance(WbAxis::Red),
        Self::WhiteBalance(WbAxis::Blue),
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CalibrationCoordinate {
    Delta(BodyId, DeltaAxis),
    ModeExposure(BodyId, ExposureModeId),
    ModeWhiteBalance(BodyId, WbModeClass, WbAxis),
    Capture(crate::CaptureId, CaptureAxis),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum CalibrationCovarianceVersion {
    V1,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationJointCovariance {
    version: CalibrationCovarianceVersion,
    coordinates: Vec<CalibrationCoordinate>,
    /// Lower triangle in row-major order.
    lower: Vec<f64>,
}

impl CalibrationJointCovariance {
    pub fn new(coordinates: Vec<CalibrationCoordinate>, lower: Vec<f64>) -> Result<Self> {
        let covariance = Self {
            version: CalibrationCovarianceVersion::V1,
            coordinates,
            lower,
        };
        if !covariance.valid() {
            return Err(FitError::Hierarchy(
                "invalid joint calibration covariance".into(),
            ));
        }
        Ok(covariance)
    }

    pub fn coordinates(&self) -> &[CalibrationCoordinate] {
        &self.coordinates
    }

    pub fn at(&self, row: usize, column: usize) -> f64 {
        let (row, column) = (row.max(column), row.min(column));
        self.lower[row * (row + 1) / 2 + column]
    }

    pub(super) fn index(&self) -> BTreeMap<CalibrationCoordinate, usize> {
        self.coordinates
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, coordinate)| (coordinate, i))
            .collect()
    }

    fn valid(&self) -> bool {
        let n = self.coordinates.len();
        n.checked_mul(n + 1)
            .is_some_and(|length| length / 2 == self.lower.len())
            && self.coordinates.iter().collect::<BTreeSet<_>>().len() == n
            && self.lower.iter().all(|entry| entry.is_finite())
            && (0..n).all(|row| self.at(row, row) >= 0.0)
    }
}

#[derive(Clone, Debug)]
pub struct NativeCalibration {
    pub pin: CalibrationPin,
    pub certificate: StationarityReport,
    pub captures: Vec<crate::CaptureNuisance>,
    pub origin_sets: Vec<CaptureOriginSet>,
    pub capture_gauges: Vec<crate::CaptureGauge>,
    pub sample_exclusions: Vec<SampleExclusion>,
    pub realizations: Vec<RealizationParameters>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureOriginSet {
    pub families: Vec<FamilyTargetId>,
    pub sd: Option<looklab_model::file::ExposureOriginSd>,
}

pub(super) fn resolved_capture_gauges(
    input: &HierInput,
    gauges: &[ComponentGauge],
    previous: &[crate::CaptureGauge],
    options: &FitOptions,
) -> Vec<crate::CaptureGauge> {
    fn references<M: Copy + Ord>(
        input: &HierInput,
        mode: impl Fn(&HierImage) -> M,
        preferred: impl Fn(&BodyId, M) -> bool,
        old: impl Fn(&BodyId, M) -> Option<usize>,
        options: &FitOptions,
    ) -> Vec<(BodyId, M)> {
        fn root(parents: &[usize], mut node: usize) -> usize {
            while parents[node] != node {
                node = parents[node];
            }
            node
        }
        fn link(parents: &mut [usize], left: usize, right: usize) {
            let a = root(parents, left);
            let b = root(parents, right);
            parents[b] = a;
        }
        let mut parents = Vec::new();
        let mut modes = BTreeMap::<(BodyId, M), usize>::new();
        let mut families = BTreeMap::new();
        let mut captures = BTreeMap::new();
        let mut counts = Vec::<(BTreeSet<crate::types::CaptureKey>, usize)>::new();
        for body in &input.bodies {
            for realization in &body.realizations {
                for tag in &realization.images {
                    if !has_native_mass(tag, options) {
                        continue;
                    }
                    let node = *modes
                        .entry((body.id.clone(), mode(tag)))
                        .or_insert_with(|| {
                            let node = parents.len();
                            parents.push(node);
                            counts.push((BTreeSet::new(), 0));
                            node
                        });
                    if let Some(other) = families.insert(&realization.target, node) {
                        link(&mut parents, node, other);
                    }
                    if let Some(key) = tag.image.capture_key() {
                        counts[node].0.insert(key);
                        if let Some(other) = captures.insert(key, node) {
                            link(&mut parents, node, other);
                        }
                    } else {
                        counts[node].1 += 1;
                    }
                }
            }
        }
        let mut components = BTreeMap::<usize, Vec<((BodyId, M), usize)>>::new();
        for (key, node) in modes {
            components
                .entry(root(&parents, node))
                .or_default()
                .push((key, node));
        }
        let mut result: Vec<_> = components
            .into_values()
            .map(|members| {
                let ((body, mode), _) = members
                    .into_iter()
                    .min_by_key(|((body, mode), node)| {
                        (
                            !preferred(body, *mode),
                            old(body, *mode).unwrap_or(usize::MAX),
                            core::cmp::Reverse(counts[*node].0.len() + counts[*node].1),
                            (body.clone(), *mode),
                        )
                    })
                    .expect("nonempty mode component");
                (body, mode)
            })
            .collect();
        result.sort();
        result
    }
    let exposure = references(
        input,
        |tag| tag.image.exposure_mode,
        |body, mode| {
            gauges.iter().any(|gauge| {
                body.as_str() == gauge.designated.as_str() && mode == gauge.exposure_mode
            })
        },
        |body, mode| {
            previous.iter().position(|entry| matches!(entry, crate::CaptureGauge::Exposure { body: id, mode: candidate } if id == body && *candidate == mode))
        },
        options,
    );
    let wb = references(
        input,
        |tag| tag.wb_mode,
        |body, mode| {
            gauges
                .iter()
                .any(|gauge| body.as_str() == gauge.designated.as_str() && mode == gauge.wb_mode)
        },
        |body, mode| {
            previous.iter().position(|entry| matches!(entry, crate::CaptureGauge::Wb { body: id, mode: candidate } if id == body && *candidate == mode))
        },
        options,
    );
    exposure
        .into_iter()
        .map(|(body, mode)| crate::CaptureGauge::Exposure { body, mode })
        .chain(
            wb.into_iter()
                .map(|(body, mode)| crate::CaptureGauge::Wb { body, mode }),
        )
        .collect()
}

fn capture_origin_sets(
    input: &HierInput,
    records: &[crate::CaptureNuisance],
    prior_sd: f64,
    options: &FitOptions,
    eligibility: &[RealizationResume],
) -> Vec<CaptureOriginSet> {
    let families: Vec<_> = input
        .families
        .iter()
        .map(|family| family.target.clone())
        .collect();
    let mut links = BTreeMap::<crate::CaptureId, BTreeSet<usize>>::new();
    let mut hints = BTreeMap::new();
    for body in &input.bodies {
        for realization in &body.realizations {
            let family = families
                .iter()
                .position(|target| *target == realization.target)
                .expect("validated family");
            let eligibility = eligibility
                .iter()
                .find(|entry| entry.id == realization.id && entry.target == realization.target);
            for (index, tag) in realization.images.iter().enumerate() {
                if !has_native_mass(tag, options)
                    || eligibility
                        .and_then(|entry| entry.pinned_look_exclusions.get(index))
                        .and_then(Option::as_ref)
                        .is_some_and(|record| record.record.unusable.is_some())
                {
                    continue;
                }
                if let Some(id) = tag.image.capture_id {
                    links.entry(id).or_default().insert(family);
                    hints
                        .entry(id)
                        .or_insert(tag.image.exposure_hint.clamp(-8.0, 8.0));
                }
            }
        }
    }
    let mut sets: Vec<BTreeSet<usize>> = (0..families.len()).map(|i| BTreeSet::from([i])).collect();
    for linked in links.values() {
        let mut merged = linked.clone();
        sets.retain(|set| {
            if set.is_disjoint(linked) {
                true
            } else {
                merged.extend(set);
                false
            }
        });
        sets.push(merged);
    }
    sets.into_iter()
        .map(|set| {
            let mut members: Vec<_> = set.iter().map(|&i| families[i].clone()).collect();
            members.sort();
            let values = records
                .iter()
                .filter(|record| {
                    links
                        .get(&record.id)
                        .is_some_and(|linked| !set.is_disjoint(linked))
                })
                .map(|record| (None, record.exposure - hints[&record.id]));
            CaptureOriginSet {
                families: members,
                sd: crate::uncertainty::exposure_origin_sd(values, prior_sd),
            }
        })
        .collect()
}

#[derive(Clone, Debug)]
pub enum NativeAttempt<T> {
    Certified(T),
    Unfinished(Box<HierState>, CheckpointProgress),
    NotFitted(NotFitted),
}

#[derive(Clone, Debug)]
pub struct NotFitted {
    pub reason: looklab_schema::NotFittedReason,
    pub realizations: Vec<RealizationParameters>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CheckpointProgress {
    Advanced {
        no_proposal: Option<JointNoProposal>,
    },
    Stalled(NumericalFailure),
}

impl CheckpointProgress {
    fn from_improvement(
        improved: bool,
        no_proposal: Option<JointNoProposal>,
        failure: impl FnOnce() -> NumericalFailure,
    ) -> Self {
        if improved {
            Self::Advanced { no_proposal }
        } else {
            Self::Stalled(failure())
        }
    }
}

#[derive(Clone, Debug)]
pub struct FamilyNativeFit {
    pub fit: HierarchicalFit,
    pub endpoint: FamilyNativeEndpoint,
    pub native_log_sigma: BTreeMap<ContributorId, f64>,
}

#[derive(Clone, Debug)]
pub struct FamilyNativeEndpoint(NativeStageMemo);

impl FamilyNativeEndpoint {
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.0.to_verified_bytes()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        NativeStageMemo::from_bytes(bytes).map(Self)
    }
}

#[derive(Clone, Debug)]
pub struct RecipeModeOffset {
    pub exposure: Vec<ExposureOffset>,
    pub wb: Vec<(WbModeClass, [f64; 2])>,
}

#[derive(Clone, Debug)]
pub struct RecipeRealizationFit {
    pub parameters: RealizationParameters,
    pub response_covariance: Option<looklab_model::file::ResponseCovarianceEstimate>,
    pub local_modes: Option<RecipeModeOffset>,
    pub certificate: Option<StationarityReport>,
    pub hold: Option<RecipeHold>,
    pub sample_exclusions: Vec<SampleExclusion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipeHold {
    Infeasible,
    WorkLimit,
    NotStationary,
    NotFitted(looklab_schema::NotFittedReason),
}

#[derive(Clone, Debug)]
pub struct RecipeFit {
    pub realizations: Vec<RecipeRealizationFit>,
}

pub(super) fn prior_log_sigma(options: &FitOptions) -> f64 {
    let (a, b) = options.sigma_prior;
    (0.5 * libm::log(b / a)).clamp(-6.0, 6.0)
}

#[derive(Clone, Copy)]
pub(super) enum NativeMode<'a> {
    Legacy,
    Calibration,
    Family(&'a CalibrationPin),
    Experimental,
}

impl NativeMode<'_> {
    pub(super) fn fixed(self) -> bool {
        matches!(self, Self::Family(_))
    }

    pub(super) fn strict(self) -> bool {
        !matches!(self, Self::Legacy)
    }

    pub(super) fn fingerprint(self, input: &HierInput, options: &HierOptions) -> HierFingerprint {
        if !self.strict() {
            return fingerprint(input, options);
        }
        let digest = scoped_digest(input, options, self);
        HierFingerprint(u64::from_le_bytes(
            digest.0[..8].try_into().expect("digest prefix"),
        ))
    }

    pub(super) fn resume_matches(
        self,
        state: &HierState,
        input: &HierInput,
        options: &HierOptions,
    ) -> bool {
        if self.strict() {
            state.generation.resumable() && state.fingerprint == self.fingerprint(input, options)
        } else {
            resume_matches(state, input, options)
        }
    }
}

fn scoped_digest(
    input: &HierInput,
    options: &HierOptions,
    mode: NativeMode<'_>,
) -> NativeStageDigest {
    let gauges = match mode {
        NativeMode::Family(pin) => std::slice::from_ref(&pin.gauge),
        _ => &options.gauges,
    };
    let mut identity_options = options.clone();
    identity_options.resume = None;
    identity_options.fit.max_sweeps = 0;
    identity_options.fit.sweep_budget = 0.0;
    identity_options.outer_iterations = 0;
    identity_options.body_iterations = 0;
    let base = native_stage::digest_with_gauges(input, &identity_options, Ok(gauges));
    let mut digest = Sha256::new();
    digest.update(match mode {
        NativeMode::Calibration => b"looklab/calibration-release\0".as_slice(),
        NativeMode::Family(_) => b"looklab/family-update\0".as_slice(),
        NativeMode::Experimental => b"looklab/experimental-calibration\0".as_slice(),
        NativeMode::Legacy => unreachable!(),
    });
    digest.update(base.0);
    let mut sigma = Cow::Borrowed(&options.pinned_sigma);
    if matches!(mode, NativeMode::Family(_)) && !sigma.is_empty() {
        let mut contributors = contributors_of(&input.bodies);
        contributors.extend(
            options
                .reserved_holdouts
                .iter()
                .flat_map(|reserved| reserved.images.iter().map(|tag| tag.image.contributor)),
        );
        if sigma.keys().any(|id| !contributors.contains(id)) {
            sigma = Cow::Owned(
                sigma
                    .iter()
                    .filter(|(id, _)| contributors.contains(id))
                    .map(|(&id, &scale)| (id, scale))
                    .collect(),
            );
        }
    }
    digest.update(
        postcard::to_allocvec(&(
            sigma.as_ref(),
            &options.pinned_lambdas,
            &options.gauge_scopes,
        ))
        .expect("fit options serialize"),
    );
    if !options.pinned_native_exposures.is_empty() {
        digest.update(
            postcard::to_allocvec(&options.pinned_native_exposures)
                .expect("pin exposure serializes"),
        );
    }
    if let NativeMode::Family(pin) = mode {
        digest.update(
            postcard::to_allocvec(&(&pin.bodies, &pin.gauge))
                .expect("calibration geometry serializes"),
        );
        if let Some(covariance) = &pin.joint_covariance {
            digest.update(
                postcard::to_allocvec(covariance).expect("calibration covariance serializes"),
            );
        }
    }
    NativeStageDigest(digest.finalize().into())
}

fn has_native(realization: &RealizationData) -> bool {
    realization
        .images
        .iter()
        .any(|tag| tag.image.intent == ImageIntent::Native)
}

pub(super) fn has_native_mass(tag: &HierImage, options: &FitOptions) -> bool {
    tag.image.intent == ImageIntent::Native
        && crate::problem::has_likelihood_mass(
            &tag.image,
            tag.image.stage_weights.body(FitStage::Native),
            options,
        )
}

fn native_input<'a>(
    input: &'a HierInput,
    ignore_charts: bool,
    options: &FitOptions,
) -> Result<Cow<'a, HierInput>> {
    validate(input)?;
    let mut bodies = BTreeSet::new();
    for body in input
        .bodies
        .iter()
        .filter(|body| body.realizations.iter().any(has_native))
    {
        if !bodies.insert(&body.id) || body.warm.is_some() {
            return Err(FitError::Hierarchy(
                "duplicate body or warm calibration input".into(),
            ));
        }
        for realization in body
            .realizations
            .iter()
            .filter(|realization| has_native(realization))
        {
            if realization.warm.is_some()
                || !input
                    .families
                    .iter()
                    .any(|family| family.target == realization.target)
            {
                return Err(FitError::Hierarchy(
                    "expected cold realizations at declared targets".into(),
                ));
            }
        }
    }
    if input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .all(|r| !r.images.is_empty() && r.images.iter().all(|tag| has_native_mass(tag, options)))
        && (!ignore_charts || input.bodies.iter().all(|body| body.charts.is_empty()))
    {
        return Ok(Cow::Borrowed(input));
    }
    let mut input = input.clone();
    for body in &mut input.bodies {
        body.realizations.retain_mut(|realization| {
            realization
                .images
                .retain(|tag| has_native_mass(tag, options));
            !realization.images.is_empty()
        });
        if ignore_charts {
            body.charts.clear();
        }
    }
    input.bodies.retain(|body| !body.realizations.is_empty());
    if input.bodies.is_empty() {
        return Err(FitError::NoNativeImages);
    }
    Ok(Cow::Owned(input))
}

fn checkpoint(
    input: &HierInput,
    options: &HierOptions,
    mode: NativeMode<'_>,
    post: PostJoint,
) -> HierState {
    let native_families = post
        .family_results
        .into_iter()
        .map(|(id, result)| {
            (
                id,
                NativeFamily {
                    theta: result.theta,
                    lambdas: result.lambdas,
                    final_state: result.final_state.map(Into::into),
                    clip_k: result.clip_k,
                },
            )
        })
        .collect();
    build_state(
        mode.fingerprint(input, options),
        post.outer_iterations,
        input,
        &post.body_states,
        &post.realization_states,
        &post.body_states,
        &post.realization_states,
        false,
        &native_families,
        &post.firmware,
        &post.contributors,
        &post.sigma,
        post.last_body_decrement,
        false,
        post.joint_states,
        false,
    )
}

fn materialize_calibration_body(
    body: &BodyData,
    state: &BodyState,
    gauge: &ComponentGauge,
    covariance: Cov6,
) -> BodyParameters {
    let mut output = body_parameters(body, state);
    output.transform = body.transform.with_delta(state.delta, covariance);
    if body.id.as_str() == gauge.designated.as_str() {
        if !output
            .exposure
            .iter()
            .any(|entry| entry.mode == gauge.exposure_mode)
        {
            output.exposure.push(ExposureOffset {
                mode: gauge.exposure_mode,
                offset: 0.0,
            });
            output.exposure.sort_by_key(|entry| entry.mode);
        }
        if !output.wb.iter().any(|(class, _)| *class == gauge.wb_mode) {
            output.wb.push((gauge.wb_mode, [0.0; 2]));
            output.wb.sort_by_key(|(class, _)| *class);
        }
    }
    output
}

/// Fit one connected component and return only its certified native calibration.
pub fn fit_calibration_release(
    input: &HierInput,
    options: &HierOptions,
) -> Result<NativeAttempt<NativeCalibration>> {
    let input = native_input(input, false, &options.fit)?;
    if components(&input.bodies, &options.fit).len() != 1
        || options.body_pin.fixed()
        || !options.pinned_sigma.is_empty()
        || !options.firmware.is_empty()
        || !options.pinned_lambdas.is_empty()
        || !options.pinned_captures.is_empty()
        || options.pinned_origin_sd.is_some()
    {
        return Err(FitError::Hierarchy(
            "calibration release requires one free component".into(),
        ));
    }
    let mut options = options.clone();
    bind_firmware_references(&input, &mut options)?;
    let gauges: Vec<_> = gauge_bindings(
        &input.bodies,
        &components(&input.bodies, &options.fit),
        &options.gauges,
        &options.gauge_scopes,
        &options.fit,
    )?
    .into_iter()
    .map(|binding| binding.gauge)
    .collect();
    options.capture_gauges =
        resolved_capture_gauges(&input, &gauges, &options.capture_gauges, &options.fit);
    let mode = NativeMode::Calibration;
    let NativeRun {
        post,
        calibration_covariance: covariance,
        progressed,
        failure,
        no_proposal,
        ..
    } = fit_native(&input, &options, None, mode)?;
    if post.exhausted || !post.joint_converged {
        return Ok(NativeAttempt::Unfinished(
            Box::new(checkpoint(&input, &options, mode, post)),
            CheckpointProgress::from_improvement(progressed, no_proposal, || {
                failure.unwrap_or_else(|| NumericalFailure {
                    block: NumericalBlock::Joint,
                    report: unresolved_native_report(CertificateTermination::WorkLimit),
                    no_proposal: None,
                })
            }),
        ));
    }
    let gauge = post.gauges.into_iter().next().expect("one component");
    let origin_sets = capture_origin_sets(
        &input,
        &post.captures,
        options.fit.exposure_prior_sd,
        &options.fit,
        &[],
    );
    let covariance =
        covariance.ok_or_else(|| FitError::Hierarchy("missing calibration covariance".into()))?;
    let index = covariance.index();
    let bodies = input
        .bodies
        .iter()
        .zip(&post.body_states)
        .map(|(body, state)| {
            let slots = DeltaAxis::ALL
                .map(|axis| index[&CalibrationCoordinate::Delta(body.id.clone(), axis)]);
            let delta = Cov6::new(slots.map(|i| slots.map(|j| covariance.at(i, j))))
                .map_err(|error| FitError::Hierarchy(format!("calibration covariance: {error}")))?;
            Ok(materialize_calibration_body(body, state, &gauge, delta))
        })
        .collect::<Result<Vec<_>>>()?;
    let log_sigma = post
        .contributors
        .into_iter()
        .zip(post.sigma)
        .filter(|(id, _)| post.estimated_noise.contains(id))
        .collect();
    Ok(NativeAttempt::Certified(NativeCalibration {
        pin: CalibrationPin {
            bodies,
            gauge,
            log_sigma,
            joint_covariance: Some(covariance),
        },
        certificate: combine_body_certificates(post.joint_reports),
        captures: post.captures,
        origin_sets,
        capture_gauges: options.capture_gauges,
        sample_exclusions: Vec::new(),
        realizations: Vec::new(),
    }))
}

fn same_transform_source(left: &InputTransform, right: &InputTransform) -> bool {
    let same_matrix = |left: &Mat3, right: &Mat3| {
        left.0
            .iter()
            .flatten()
            .zip(right.0.iter().flatten())
            .all(|(left, right)| left.to_bits() == right.to_bits())
    };
    left.body() == right.body()
        && left.version() == right.version()
        && left.source() == right.source()
        && same_matrix(left.a0_a(), right.a0_a())
        && same_matrix(left.a0_d65(), right.a0_d65())
}

fn bind_calibration(
    input: &mut HierInput,
    options: &HierOptions,
    pin: &CalibrationPin,
) -> Result<HierOptions> {
    let fail = |id: &BodyId, cause| FitError::CalibrationPin {
        body: id.clone(),
        cause,
    };
    if options.body_pin.fixed()
        || !options.firmware.is_empty()
        || !options.pinned_lambdas.is_empty()
        || !options.pinned_sigma.is_empty()
        || !options.gauges.is_empty()
        || !options.gauge_scopes.is_empty()
    {
        return Err(FitError::Hierarchy(
            "family physics, gauges and noise must come from the calibration pin".into(),
        ));
    }
    if pin
        .joint_covariance
        .as_ref()
        .is_some_and(|covariance| !covariance.valid())
    {
        return Err(FitError::Hierarchy(
            "invalid joint calibration covariance".into(),
        ));
    }
    let mut pins = BTreeMap::new();
    for body in &pin.bodies {
        if pins.insert(&body.id, body).is_some()
            || body.transform.body().as_str() != body.id.as_str()
            || !valid_covariance(body.transform.covariance())
            || body.exposure.iter().any(|entry| !entry.offset.is_finite())
            || body
                .wb
                .iter()
                .flat_map(|(_, entries)| entries)
                .any(|entry| !entry.is_finite())
            || body
                .exposure
                .iter()
                .map(|entry| entry.mode)
                .collect::<BTreeSet<_>>()
                .len()
                != body.exposure.len()
            || body
                .wb
                .iter()
                .map(|(mode, _)| *mode)
                .collect::<BTreeSet<_>>()
                .len()
                != body.wb.len()
        {
            return Err(fail(&body.id, CalibrationPinError::InvalidBody));
        }
    }
    let designated = pin
        .bodies
        .iter()
        .find(|body| body.id.as_str() == pin.gauge.designated.as_str());
    if !designated.is_some_and(|body| {
        body.exposure
            .iter()
            .any(|entry| entry.mode == pin.gauge.exposure_mode && entry.offset == 0.0)
            && body
                .wb
                .iter()
                .any(|(class, values)| *class == pin.gauge.wb_mode && *values == [0.0; 2])
    }) {
        return Err(FitError::MissingGauge(
            "calibration omits its designated gauge coordinates".into(),
        ));
    }
    if let Some((&id, _)) = pin
        .log_sigma
        .iter()
        .find(|(_, value)| !value.is_finite() || !(-6.0..=6.0).contains(*value))
    {
        return Err(FitError::CalibrationNoise(id));
    }
    let covariance_index = pin
        .joint_covariance
        .as_ref()
        .map(CalibrationJointCovariance::index);
    let mut resumes = Vec::with_capacity(input.bodies.len());
    for body in &mut input.bodies {
        let calibrated = pins
            .get(&body.id)
            .ok_or_else(|| fail(&body.id, CalibrationPinError::MissingBody))?;
        if !same_transform_source(&calibrated.transform, &body.transform) {
            return Err(fail(&body.id, CalibrationPinError::Transform));
        }
        for tag in body
            .realizations
            .iter()
            .flat_map(|realization| &realization.images)
        {
            if !calibrated
                .exposure
                .iter()
                .any(|entry| entry.mode == tag.image.exposure_mode)
            {
                return Err(fail(
                    &body.id,
                    CalibrationPinError::ExposureMode(tag.image.exposure_mode),
                ));
            }
            if !calibrated.wb.iter().any(|(class, _)| *class == tag.wb_mode) {
                return Err(fail(&body.id, CalibrationPinError::WbClass(tag.wb_mode)));
            }
            if let Some(index) = &covariance_index
                && has_native_mass(tag, &options.fit)
            {
                let xi =
                    CalibrationCoordinate::ModeExposure(body.id.clone(), tag.image.exposure_mode);
                if !index.contains_key(&xi) {
                    return Err(FitError::Hierarchy(
                        "missing pinned calibration exposure covariance".into(),
                    ));
                }
                if WbAxis::ALL.into_iter().any(|axis| {
                    !index.contains_key(&CalibrationCoordinate::ModeWhiteBalance(
                        body.id.clone(),
                        tag.wb_mode,
                        axis,
                    ))
                }) {
                    return Err(FitError::Hierarchy(
                        "missing pinned calibration WB covariance".into(),
                    ));
                }
            }
        }
        body.transform = calibrated.transform.clone();
        resumes.push(BodyResume {
            id: body.id.clone(),
            state: BodyWarmStart {
                delta: calibrated.transform.delta(),
                exposure: calibrated.exposure.clone(),
                wb: calibrated.wb.clone(),
            },
        });
    }
    let mut options = options.clone();
    bind_firmware_references(input, &mut options)?;
    options.body_pin = BodyPin::Native(resumes);
    options.pinned_sigma = pin.log_sigma.clone();
    Ok(options)
}

fn valid_covariance(covariance: Cov6) -> bool {
    if covariance == Cov6::ZERO {
        return true;
    }
    let matrix = covariance.as_array();
    if matrix.iter().enumerate().any(|(row, entries)| {
        entries
            .iter()
            .enumerate()
            .any(|(column, value)| *value != matrix[column][row])
    }) {
        return false;
    }
    let mut factor = *matrix;
    crate::solve::factor_in_place(factor.as_flattened_mut(), 6)
}

/// Fit one free family on its exact calibration. This entry never consumes recipe evidence.
pub fn fit_family_update(
    input: &HierInput,
    options: &HierOptions,
    pin: &CalibrationPin,
) -> Result<NativeAttempt<FamilyNativeFit>> {
    let mut input = native_input(input, true, &options.fit)?.into_owned();
    if input.families.len() != 1 || !matches!(input.families[0].mode, FamilyMode::Fit) {
        return Err(FitError::Hierarchy(
            "family update requires one free family".into(),
        ));
    }
    let options = bind_calibration(&mut input, options, pin)?;
    let mode = NativeMode::Family(pin);
    let NativeRun {
        post,
        probe_covariance,
        progressed,
        failure,
        no_proposal,
        ..
    } = fit_native(&input, &options, None, mode)?;
    if post.exhausted || !post.joint_converged {
        return Ok(NativeAttempt::Unfinished(
            Box::new(checkpoint(&input, &options, mode, post)),
            CheckpointProgress::from_improvement(progressed, no_proposal, || {
                failure.unwrap_or_else(|| NumericalFailure {
                    block: NumericalBlock::Joint,
                    report: unresolved_native_report(CertificateTermination::WorkLimit),
                    no_proposal: None,
                })
            }),
        ));
    }
    let (mut start, publication_error) = prepare_hierarchical(&input, &options, post);
    let family = &input.families[0];
    if let Some(publication) = start.publications.get_mut(&family.target.family) {
        use looklab_model::file::CalibrationCovarianceState;
        let state = if pin.joint_covariance.is_some() {
            if probe_covariance.len() != publication.probes.probes.len() {
                return Err(FitError::Hierarchy(
                    "missing joint calibration probe covariance".into(),
                ));
            }
            CalibrationCovarianceState::Complete
        } else if probe_covariance.is_empty() {
            CalibrationCovarianceState::Absent
        } else {
            CalibrationCovarianceState::PartialDelta
        };
        add_calibration_covariance(
            &mut publication.probes,
            &probe_covariance,
            family.previous_support.as_ref(),
            &options.fit,
        );
        for probe in &mut publication.probes.probes {
            probe.calibration_covariance = state;
            if state != CalibrationCovarianceState::Complete {
                probe.supported_sigma = false;
                probe.supported_density = false;
                probe.supported_clusters = false;
                probe.supported_bias = false;
                probe.supported_evidence = false;
                probe.supported = false;
            }
        }
        if state != CalibrationCovarianceState::Complete {
            publication.probes.supported_fraction = 0.0;
        }
    }
    let mut fit = finish_recipe(&input, &options, &start, publication_error)?;
    fit.state.fingerprint = mode.fingerprint(&input, &options);
    let native_log_sigma = start.sigma.clone();
    let digest = scoped_digest(&input, &options, mode);
    Ok(NativeAttempt::Certified(FamilyNativeFit {
        fit,
        endpoint: FamilyNativeEndpoint(NativeStageMemo::new(digest, start)),
        native_log_sigma,
    }))
}

fn add_calibration_covariance(
    probes: &mut ProbeUncertainty,
    moments: &[component::ProbeCalibrationCovariance],
    previous: Option<&PreviousSupport>,
    options: &FitOptions,
) {
    if moments.is_empty() {
        return;
    }
    let mut supported = 0;
    for (index, (probe, moment)) in probes.probes.iter_mut().zip(moments).enumerate() {
        if moment.unavailable {
            probe.support_withheld = true;
            probe.pre_clip_reliable = false;
            probe.supported_sigma = false;
            probe.supported = false;
            continue;
        }
        for i in 0..3 {
            for j in 0..3 {
                probe.covariance[i][j] += moment.pre[i][j];
                probe.post_covariance[i][j] += moment.post[i][j];
            }
        }
        if probe.post_covariance_state == looklab_model::file::PostCovarianceState::PartlyClipped {
            crate::uncertainty::mark_partly_clipped(probe);
        }
        let sigma = |covariance: &[[f64; 3]; 3]| {
            (0..3)
                .map(|i| covariance[i][i])
                .sum::<f64>()
                .max(0.0)
                .sqrt()
        };
        probe.sigma_de = sigma(&probe.covariance);
        probe.post_sigma_de = sigma(&probe.post_covariance);
        let flags = crate::uncertainty::mark_support(
            probe.post_band_sigma(),
            probe.bias_de,
            probe.density,
            probe.clusters,
            0.0,
            previous
                .filter(|support| {
                    support.uncertainty_method == probe.uncertainty_method
                        && support.calibration_covariance.is_complete()
                        && support.fit_covariance.is_complete()
                })
                .and_then(|support| support.sigma.get(index).copied())
                .unwrap_or(false),
            false,
            options,
        );
        probe.supported_sigma &= flags.sigma;
        probe.supported &= probe.supported_sigma;
        supported += usize::from(probe.supported);
    }
    probes.supported_fraction = supported as f64 / probes.probes.len().max(1) as f64;
}

/// Fit recipe realizations at a certified family endpoint, retaining the native revision on failure.
pub fn fit_family_recipe(
    input: &HierInput,
    native_options: &HierOptions,
    pin: &CalibrationPin,
    endpoint: &FamilyNativeEndpoint,
) -> Result<RecipeFit> {
    let mut native = native_input(input, true, &native_options.fit)?.into_owned();
    if native.bodies.len() != input.bodies.len()
        || native
            .bodies
            .iter()
            .zip(&input.bodies)
            .any(|(native, all)| native.realizations.len() != all.realizations.len())
    {
        return Err(FitError::NativeStageMismatch);
    }
    let mut options = bind_calibration(&mut native, native_options, pin)?;
    let mode = NativeMode::Family(pin);
    let (digest, start) = endpoint.0.bound_state();
    if options.resume.is_some()
        || start.fixed_endpoint
        || !start.joint_converged
        || start.exhausted
        || scoped_digest(&native, &options, mode) != digest
    {
        return Err(FitError::NativeStageMismatch);
    }
    let (states, contributors, mut sigma) = start.unpack_rows(input, &options);
    options.pinned_native_exposures.extend(pin_native_exposures(
        input,
        &start.state_indices,
        &states,
        &options.fit,
    ));
    let pinned_ids: BTreeSet<_> = options.pinned_captures.iter().map(|pin| pin.id).collect();
    options.pinned_captures.extend(
        start
            .captures
            .iter()
            .copied()
            .filter(|record| !pinned_ids.contains(&record.id)),
    );
    for (id, scale) in contributors.iter().zip(&mut sigma) {
        if let Some(pinned) = pin.log_sigma.get(id) {
            *scale = *pinned;
        } else if !start.sigma.contains_key(id) {
            *scale = prior_log_sigma(&options.fit);
        }
    }
    options
        .pinned_sigma
        .extend(contributors.iter().copied().zip(sigma.iter().copied()));
    let lambdas = native
        .families
        .iter()
        .map(|family| {
            (
                family.target.clone(),
                start.native_families[&family.target.family].lambdas,
            )
        })
        .collect();
    let mut remaining = options.fit.sweep_budget;
    let mut realizations = Vec::new();
    for (body_index, body) in input.bodies.iter().enumerate() {
        let body_state = &start.body_states[body_index];
        for (index, realization) in body.realizations.iter().enumerate() {
            let slot = start.state_indices[body_index][index];
            let native_params = || {
                realization_parameters(
                    &native.bodies[body_index].realizations[index],
                    &start.realization_states[slot],
                    false,
                    &options,
                )
            };
            if !realization
                .images
                .iter()
                .any(|tag| tag.image.intent == ImageIntent::Recipe)
            {
                realizations.push(RecipeRealizationFit {
                    parameters: native_params(),
                    response_covariance: None,
                    local_modes: None,
                    certificate: None,
                    hold: None,
                    sample_exclusions: Vec::new(),
                });
                continue;
            }
            let local_body = BodyData {
                id: body.id.clone(),
                transform: body.transform.clone(),
                default_mode: body.default_mode,
                default_wb_mode: body.default_wb_mode,
                charts: Vec::new(),
                warm: None,
                realizations: vec![realization.clone()],
            };
            let mut candidate_body = body_state.clone();
            let mut candidate_states = [states[slot].clone()];
            let mut certificate = None;
            let mut response_covariance = None;
            let mut hold = RecipeHold::NotStationary;
            for _ in 0..options.fit.max_sweeps.max(1) {
                let outcome = fit_body_with_modes(
                    &local_body,
                    &[0],
                    &mut candidate_states,
                    &mut candidate_body,
                    &start.look_map,
                    &start.firmware,
                    &pin.gauge,
                    false,
                    false,
                    &sigma,
                    &contributors,
                    &options,
                    true,
                    BodyHandoff::Project,
                    &mut remaining,
                    None,
                    &lambdas,
                    Some(body_state),
                );
                if recipe_not_fitted(realization, &candidate_states[0]) {
                    hold = RecipeHold::NotFitted(looklab_schema::NotFittedReason::NoUsableCapture);
                    break;
                }
                match outcome {
                    Ok(BodyOutcome {
                        status: BodyStatus::Complete,
                        ..
                    }) => {}
                    Ok(BodyOutcome {
                        status: BodyStatus::WorkLimit,
                        ..
                    }) => {
                        hold = RecipeHold::WorkLimit;
                        break;
                    }
                    Ok(BodyOutcome {
                        status: BodyStatus::Infeasible,
                        ..
                    })
                    | Err(
                        FitError::BodyInverseDomain
                        | FitError::EntryOutOfDomain
                        | FitError::NoSamples
                        | FitError::EmptyImage { .. },
                    ) => {
                        hold = RecipeHold::Infeasible;
                        break;
                    }
                    Err(error) => return Err(error),
                }
                // The certificate rebuilds the response template without fitted support.
                let fitted_support = candidate_states[0]
                    .response
                    .as_mut()
                    .map(|response| core::mem::take(&mut response.support));
                let objective = build_body_objective_with_modes(
                    &local_body,
                    &[0],
                    &mut candidate_states,
                    &mut candidate_body,
                    &pin.gauge,
                    false,
                    false,
                    &options,
                    true,
                    false,
                    &lambdas,
                    Some(body_state),
                )?;
                if let Some(support) = fitted_support {
                    candidate_states[0]
                        .response
                        .as_mut()
                        .expect("the same realization model is used for certification")
                        .support = support;
                }
                if !objective.blocks.iter().any(|block| {
                    block.problem.samples.iter().any(|sample| {
                        sample.weight > 0.0
                            && block.problem.images[sample.image as usize].intent
                                == ImageIntent::Recipe
                    })
                }) {
                    hold = RecipeHold::Infeasible;
                    break;
                }
                if !body_exposure_feasible(&objective, &candidate_states) {
                    hold = RecipeHold::Infeasible;
                    break;
                }
                if remaining < objective.sample_cost {
                    hold = RecipeHold::WorkLimit;
                    break;
                }
                remaining -= objective.sample_cost;
                let precision = [[0.0; 6]; 6];
                let passes = body_pass_objective(
                    &objective,
                    &local_body,
                    &candidate_body,
                    |slot| &candidate_states[slot],
                    &start.look_map,
                    &start.firmware,
                    &sigma,
                    &contributors,
                    &options,
                    &precision,
                    false,
                    None,
                )?;
                if passes.iter().any(|pass| pass.infeasible) {
                    hold = RecipeHold::Infeasible;
                    break;
                }
                let layouts: Vec<_> = objective
                    .blocks
                    .iter()
                    .map(|block| block.layout.clone())
                    .collect();
                let (shared, local) = body_floors(&objective, &precision, &options, None);
                let report = certify_body_pass(&passes, &layouts, &shared, &local);
                certificate = Some(report);
                if report.certificate.is_certified_stationary() {
                    response_covariance = recipe_response_covariance(
                        &objective,
                        &local_body,
                        &candidate_body,
                        &candidate_states[0],
                        &start.look_map,
                        &start.firmware,
                        &sigma,
                        &contributors,
                        &options,
                        None,
                    )?;
                    break;
                }
            }
            if certificate.is_some_and(|report| report.certificate.is_certified_stationary()) {
                let exposure = candidate_body
                    .xi
                    .into_iter()
                    .filter(|(mode, _)| {
                        !body_state
                            .xi
                            .iter()
                            .any(|(calibrated, _)| calibrated == mode)
                    })
                    .map(|(mode, offset)| ExposureOffset { mode, offset })
                    .collect();
                let wb = candidate_body
                    .omega
                    .into_iter()
                    .filter(|(mode, _)| {
                        !body_state
                            .omega
                            .iter()
                            .any(|(calibrated, _)| calibrated == mode)
                    })
                    .collect();
                realizations.push(RecipeRealizationFit {
                    parameters: {
                        let mut parameters = realization_parameters(
                            realization,
                            &candidate_states[0],
                            true,
                            &options,
                        );
                        if parameters
                            .model
                            .as_ref()
                            .is_some_and(|model| model.parameter_ids().is_empty())
                        {
                            parameters.model = None;
                        }
                        parameters
                    },
                    response_covariance,
                    local_modes: Some(RecipeModeOffset { exposure, wb }),
                    certificate,
                    hold: None,
                    sample_exclusions: pinned_look_exclusions(&candidate_states),
                });
            } else {
                realizations.push(RecipeRealizationFit {
                    parameters: {
                        let mut parameters = native_params();
                        let screened = realization_parameters(
                            realization,
                            &candidate_states[0],
                            false,
                            &options,
                        );
                        parameters.capture_eligibility = screened.capture_eligibility;
                        parameters.not_fitted = screened.not_fitted;
                        parameters
                    },
                    response_covariance: None,
                    local_modes: None,
                    certificate,
                    hold: Some(hold),
                    sample_exclusions: pinned_look_exclusions(&candidate_states),
                });
            }
        }
    }
    Ok(RecipeFit { realizations })
}

#[derive(Clone, Debug)]
pub struct RealizationEligibility {
    pub id: BodyRealizationId,
    pub target: FamilyTargetId,
    pub capture_eligibility: Vec<looklab_schema::CaptureEligibility>,
}

fn remap_experimental_eligibility(
    input: &HierInput,
    options: &FitOptions,
    id: &BodyRealizationId,
    target: &FamilyTargetId,
    records: &mut [looklab_schema::CaptureEligibility],
) {
    if records.is_empty() {
        return;
    }
    let original = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .find(|realization| &realization.id == id && &realization.target == target)
        .expect("original calibration realization");
    let indices: Vec<_> = original
        .images
        .iter()
        .enumerate()
        .filter(|(_, image)| has_native_mass(image, options))
        .map(|(index, _)| index)
        .collect();
    for record in records {
        record.image = indices[record.image];
    }
}

/// Eligibility captured by an unfinished experimental fit, in original input image order.
pub fn experimental_checkpoint_eligibility(
    input: &HierInput,
    options: &FitOptions,
    checkpoint: &HierState,
) -> Vec<RealizationEligibility> {
    checkpoint
        .realizations
        .iter()
        .map(|entry| {
            let mut capture_eligibility: Vec<_> = entry
                .pinned_look_exclusions
                .iter()
                .flatten()
                .map(|record| record.record.clone())
                .collect();
            remap_experimental_eligibility(
                input,
                options,
                &entry.id,
                &entry.target,
                &mut capture_eligibility,
            );
            RealizationEligibility {
                id: entry.id.clone(),
                target: entry.target.clone(),
                capture_eligibility,
            }
        })
        .collect()
}

/// Calibrate a new body in the frame of existing family targets; no Look is estimated.
pub fn fit_experimental_body_calibration(
    input: &HierInput,
    options: &HierOptions,
) -> Result<NativeAttempt<NativeCalibration>> {
    let original_input = input;
    let input = native_input(input, false, &options.fit)?;
    if input.bodies.len() != 1
        || input
            .families
            .iter()
            .any(|family| !matches!(family.mode, FamilyMode::Pinned(_)))
        || options.body_pin.fixed()
        || !options.gauges.is_empty()
        || !options.gauge_scopes.is_empty()
    {
        return Err(FitError::Hierarchy(
            "experimental calibration requires one free body and pinned targets".into(),
        ));
    }
    let body = &input.bodies[0];
    let gauge = ComponentGauge {
        designated: body.transform.body().clone(),
        exposure_mode: body.default_mode,
        wb_mode: body.default_wb_mode,
        anchored_delta: true,
    };
    let mut options = options.clone();
    bind_firmware_references(&input, &mut options)?;
    options.gauges = vec![gauge.clone()];
    let (mut fit, progressed, _) =
        fit_realizations_native(&input, &options, NativeMode::Experimental, false)?;
    for parameters in &mut fit.realizations {
        remap_experimental_eligibility(
            original_input,
            &options.fit,
            &parameters.id,
            &parameters.target,
            &mut parameters.capture_eligibility,
        );
    }
    if let Some(reason) = fit.diagnostics.not_fitted {
        return Ok(NativeAttempt::NotFitted(NotFitted {
            reason,
            realizations: fit.realizations,
        }));
    }
    if !fit.diagnostics.converged {
        return Ok(NativeAttempt::Unfinished(
            Box::new(fit.state),
            CheckpointProgress::from_improvement(progressed, None, || NumericalFailure {
                block: NumericalBlock::Body(body.id.clone()),
                report: fit
                    .diagnostics
                    .native_body_certificate
                    .unwrap_or_else(|| unresolved_native_report(CertificateTermination::WorkLimit)),
                no_proposal: None,
            }),
        ));
    }
    let state = BodyState::from_warm(&fit.state.bodies[0].state);
    let covariance = experimental_covariance(&input, body, &state, &options, &fit, &gauge)?;
    Ok(NativeAttempt::Certified(NativeCalibration {
        pin: CalibrationPin {
            bodies: vec![materialize_calibration_body(
                body, &state, &gauge, covariance,
            )],
            gauge,
            log_sigma: fit.profiled_sigma,
            joint_covariance: None,
        },
        certificate: fit
            .diagnostics
            .native_body_certificate
            .expect("certified body state"),
        captures: fit.captures,
        origin_sets: capture_origin_sets(
            &input,
            &options.pinned_captures,
            options.fit.exposure_prior_sd,
            &options.fit,
            &fit.state.realizations,
        ),
        capture_gauges: options.capture_gauges,
        sample_exclusions: fit.diagnostics.sample_exclusions,
        realizations: fit.realizations,
    }))
}

/// The supplied fit must be certified at the native endpoint.
fn experimental_covariance(
    input: &HierInput,
    body: &BodyData,
    state: &BodyState,
    options: &HierOptions,
    fit: &RealizationFit,
    gauge: &ComponentGauge,
) -> Result<Cov6> {
    let error = || FitError::Hierarchy("experimental calibration covariance unavailable".into());
    let contributors = contributors_of(&input.bodies);
    let mut sigma = vec![prior_log_sigma(&options.fit); contributors.len()];
    for (value, id) in sigma.iter_mut().zip(&contributors) {
        if let Some(log_sigma) = fit
            .profiled_sigma
            .get(id)
            .or_else(|| options.pinned_sigma.get(id))
        {
            *value = *log_sigma;
        }
    }
    let looks = fit
        .families
        .iter()
        .map(|family| (family.target.family.clone(), family.look.clone()))
        .collect();
    let firmware = options.firmware.iter().cloned().collect();
    let mut states: Vec<_> = body
        .realizations
        .iter()
        .zip(&fit.state.realizations)
        .map(|(realization, resume)| {
            let mut seeded = realization.clone();
            seeded.warm = Some(resume.state.clone());
            let mut state = RealizationState::initial(&seeded, options.fit.clip_prior.0);
            state
                .pinned_look_exclusions
                .clone_from(&resume.pinned_look_exclusions);
            state
        })
        .collect();
    let mut state = state.clone();
    let objective = build_body_objective(
        body,
        &state_indices(&input.bodies)[0],
        &mut states,
        &mut state,
        gauge,
        true,
        true,
        options,
        false,
        false,
        &options.pinned_lambdas,
    )?;
    let precision = body
        .transform
        .covariance()
        .precision()
        .map_err(|_| error())?;
    let mut passes = body_pass_objective(
        &objective,
        body,
        &state,
        |slot| &states[slot],
        &looks,
        &firmware,
        &sigma,
        &contributors,
        options,
        &precision,
        false,
        None,
    )?;
    let layouts: Vec<_> = objective
        .blocks
        .iter()
        .map(|block| block.layout.clone())
        .collect();
    for pass in &mut passes {
        pass.gradient.fill(0.0);
    }
    let mut covariance = [[0.0; 6]; 6];
    for axis in 0..6 {
        passes[0].gradient[layouts[0].delta[axis]] = -1.0;
        let step = solve_body_step(&passes, &layouts, 0.0).ok_or_else(error)?;
        passes[0].gradient[layouts[0].delta[axis]] = 0.0;
        for (row, &column) in covariance.iter_mut().zip(&layouts[0].delta) {
            row[axis] = step.shared[column];
        }
    }
    Cov6::new(core::array::from_fn(|i| {
        core::array::from_fn(|j| 0.5 * (covariance[i][j] + covariance[j][i]))
    }))
    .map_err(|_| error())
}

#[cfg(all(test, feature = "synth"))]
mod tests {
    use super::*;
    use crate::{CaptureId, CaptureNuisance};

    #[test]
    fn checkpoint_progress_preserves_joint_no_proposal_without_reclassifying() {
        let no_proposal = Some(JointNoProposal {
            component: 0,
            sweep: 8,
            reason: looklab_schema::NoProposalReason::NoEligibleCandidate,
        });
        let failure = NumericalFailure {
            block: NumericalBlock::Joint,
            report: unresolved_native_report(CertificateTermination::WorkLimit),
            no_proposal,
        };
        for diagnostic in [no_proposal, None] {
            assert_eq!(
                CheckpointProgress::from_improvement(true, diagnostic, || {
                    panic!("improved checkpoint must not need a failure report")
                }),
                CheckpointProgress::Advanced {
                    no_proposal: diagnostic,
                }
            );
            let failure = NumericalFailure {
                no_proposal: diagnostic,
                ..failure.clone()
            };
            assert_eq!(
                CheckpointProgress::from_improvement(false, diagnostic, || failure.clone()),
                CheckpointProgress::Stalled(failure)
            );
        }
    }

    #[test]
    fn origin_sets_and_mode_references_follow_recorded_capture_links() {
        let mut input = crate::synth::multi_body(&crate::synth::MultiBodyConfig {
            bodies: 1,
            look_families: 3,
            images_per_body: 3,
            samples_per_image: 4,
            ..Default::default()
        })
        .body_data();
        let body = &mut input.bodies[0];
        let template = body.realizations[0].clone();
        body.realizations = input
            .families
            .iter()
            .map(|family| {
                let mut realization = template.clone();
                realization.target = family.target.clone();
                realization.images.truncate(1);
                realization
            })
            .collect();
        let linked = CaptureId::Rerender {
            credential: [1; 16],
            group: [8; 16],
        };
        let isolated = CaptureId::Rerender {
            credential: [2; 16],
            group: [8; 16],
        };
        let extra = CaptureId::Image([3; 16]);
        for (index, realization) in body.realizations.iter_mut().enumerate() {
            for tag in &mut realization.images {
                tag.image.capture_id = Some(if index < 2 { linked } else { isolated });
                tag.image.exposure_mode = ExposureModeId(index as u32);
                tag.wb_mode = WbModeClass(index as u32);
                tag.image.exposure_hint = 0.0;
            }
        }
        let mut additional = body.realizations[0].images[0].clone();
        additional.image.capture_id = Some(extra);
        body.realizations[0].images.push(additional);
        let mut bridge = body.realizations[0].images[0].clone();
        bridge.image.sample_trust = Some(vec![0.0; bridge.image.samples.n()].into());
        body.realizations[2].images.push(bridge);
        let expected_members: BTreeSet<_> = body.realizations[..2]
            .iter()
            .map(|r| r.target.clone())
            .collect();
        let isolated_member = body.realizations[2].target.clone();
        let body_id = body.id.clone();
        let gauge = ComponentGauge {
            designated: body.transform.body().clone(),
            exposure_mode: ExposureModeId(0),
            wb_mode: WbModeClass(0),
            anchored_delta: false,
        };
        let records =
            [(linked, -0.2), (extra, 0.2), (isolated, 0.0)].map(|(id, exposure)| CaptureNuisance {
                id,
                exposure,
                wb_log_r: 0.0,
                wb_log_b: 0.0,
                covariance: [[0.0; 3]; 3],
            });
        let sets = capture_origin_sets(&input, &records, 0.3, &FitOptions::default(), &[]);
        assert_eq!(sets.len(), 2);
        let pair = sets.iter().find(|set| set.families.len() == 2).unwrap();
        assert_eq!(
            pair.families.iter().cloned().collect::<BTreeSet<_>>(),
            expected_members
        );
        assert!((pair.sd.unwrap().get() - 0.2).abs() < 1e-12);
        let single = sets
            .iter()
            .find(|set| set.families == [isolated_member.clone()])
            .unwrap();
        assert_eq!(single.sd.unwrap().get(), 0.3);

        let refs = resolved_capture_gauges(&input, &[gauge], &[], &FitOptions::default());
        assert_eq!(
            refs,
            vec![
                crate::CaptureGauge::Exposure {
                    body: body_id.clone(),
                    mode: ExposureModeId(0)
                },
                crate::CaptureGauge::Exposure {
                    body: body_id.clone(),
                    mode: ExposureModeId(2)
                },
                crate::CaptureGauge::Wb {
                    body: body_id.clone(),
                    mode: WbModeClass(0)
                },
                crate::CaptureGauge::Wb {
                    body: body_id,
                    mode: WbModeClass(2)
                },
            ]
        );
    }
}
