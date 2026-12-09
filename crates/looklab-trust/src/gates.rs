// SPDX-License-Identifier: AGPL-3.0-or-later
//! Release gates against the previous version and the anchor ([docs/05 §8]).
//!
//! Root non-regression compares each version's ΔE to the admitted root observations,
//! not to the anchor prediction. Drift is measured on post-clip predictions, with
//! pre-clip `J'` and hue drift bounded by the same ceiling. Every input validation
//! failure is a violation and fails the gate: an omitted probe cannot pass.

use std::collections::{BTreeMap, BTreeSet};

use looklab_model::ProbeId;
use serde::{Deserialize, Serialize};

use crate::params::TrustParams;
pub use crate::root_context::{
    BoundRootCase, BoundRootComparisons, ROOT_CONTEXT_METHOD, RootCasePrediction,
    RootComparisonStatus, RootContextReport, RootMissingAdmission,
};

use crate::region::{EXPOSURE_MAX, EXPOSURE_MIN};

/// Smallest soft-clip derivative at which the pre-clip value counts as identified
/// (docs/05 §8). The fit sets [`ProbeEstimate::pre_clip_identified`].
pub const IDENTIFIED_CLIP_DERIVATIVE: f64 = 0.25;

/// The support causes at one probe (docs/05 §8). The fit decides each one; trust
/// gates read them and never re-derive a threshold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSupport {
    /// The post-clip σ passed the enter or the exit threshold.
    pub sigma: bool,
    /// The region's density reached the absolute floor.
    pub density: bool,
    /// The probe has enough distinct-image clusters.
    pub clusters: bool,
    /// `|b_p|` passed the enter or the exit threshold.
    pub bias: bool,
    /// Independent held-out model-error evidence exists for the probe's output
    /// encoding and colour/exposure cell. Records written before this cause existed
    /// deserialize as satisfied; their published support stands.
    #[serde(default = "evidence_default")]
    pub evidence: bool,
}

fn evidence_default() -> bool {
    true
}

impl ProbeSupport {
    /// A probe is supported only when every cause is.
    pub fn supported(&self) -> bool {
        self.sigma && self.density && self.clusters && self.bias && self.evidence
    }
}

/// One version's prediction at one probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeEstimate {
    pub id: ProbeId,
    #[serde(default)]
    pub uncertainty_method: looklab_model::file::ProbeUncertaintyMethod,
    #[serde(default)]
    pub calibration_covariance: looklab_model::file::CalibrationCovarianceState,
    #[serde(default)]
    pub fit_covariance: looklab_model::file::FitCovarianceState,
    #[serde(default)]
    pub band_factor: looklab_model::file::BandFactor,
    #[serde(default)]
    pub sampling_covariance: looklab_model::file::ProbeSamplingCovariance,
    #[serde(default)]
    pub post_covariance_state: looklab_model::file::PostCovarianceState,
    /// Pre-clip `J'a'b'` the Look defines.
    pub pre_clip: [f64; 3],
    /// `σ_ΔE` of the pre-clip prediction.
    pub sigma_pre_clip: f64,
    /// Post-clip `J'a'b'` after the reference encoding and the version's soft clip.
    pub post_clip: [f64; 3],
    /// `σ_ΔE` of the post-clip prediction.
    pub sigma_post_clip: f64,
    /// Post-clip ΔE standard deviation from the exposure reference only.
    #[serde(default)]
    pub origin_sigma_post_clip: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_origin_set: Option<looklab_model::file::ExposureOriginSetId>,
    /// `|b_p|`: the identity-prior-attributable bias, ΔE.
    pub bias_de: f64,
    /// The fit's per-cause support flags (docs/05 §8).
    pub support: ProbeSupport,
    /// The pre-clip value is identified in this version (see [`IDENTIFIED_CLIP_DERIVATIVE`]).
    pub pre_clip_identified: bool,
}

impl ProbeEstimate {
    pub fn supported(&self) -> bool {
        self.calibration_covariance.is_complete()
            && self.fit_covariance.is_complete()
            && self.post_covariance_state == looklab_model::file::PostCovarianceState::Estimated
            && self.support.supported()
    }

    pub fn post_band_sigma(&self) -> f64 {
        self.band_factor
            .sigma(self.sigma_post_clip, &self.sampling_covariance.post)
    }

    pub fn pre_band_sigma(&self) -> f64 {
        self.band_factor
            .sigma(self.sigma_pre_clip, &self.sampling_covariance.pre)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VersionProbes {
    pub probes: Vec<ProbeEstimate>,
}

/// An admitted root session's measured `J'a'b'` at one probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RootObservation {
    pub id: ProbeId,
    pub jab: [f64; 3],
}

/// Probes supported in any version published since the current anchor.
/// Re-anchoring restarts the set from the new anchor (docs/05 §8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GatedUnion {
    probes: BTreeSet<ProbeId>,
}

impl GatedUnion {
    /// The union a re-anchor starts from: the new anchor's supported probes.
    pub fn at_anchor(anchor: &VersionProbes) -> Self {
        let mut union = Self::default();
        union.include(anchor);
        union
    }

    pub fn include(&mut self, version: &VersionProbes) {
        self.probes.extend(
            version
                .probes
                .iter()
                .filter(|probe| probe.supported())
                .map(|probe| probe.id.clone()),
        );
    }

    pub fn contains(&self, probe: &ProbeId) -> bool {
        self.probes.contains(probe)
    }

    pub fn for_transition(&self, candidate: &VersionProbes, previous: &VersionProbes) -> Self {
        let previous: BTreeMap<_, _> = previous
            .probes
            .iter()
            .map(|probe| (&probe.id, probe))
            .collect();
        Self {
            probes: candidate
                .probes
                .iter()
                .filter_map(|probe| {
                    let reference = previous.get(&probe.id)?;
                    (self.contains(&probe.id)
                        && probe.uncertainty_method == reference.uncertainty_method
                        && probe.calibration_covariance.is_complete()
                        && reference.calibration_covariance.is_complete()
                        && probe.fit_covariance.is_complete()
                        && reference.fit_covariance.is_complete())
                    .then(|| probe.id.clone())
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GateInput {
    pub candidate: VersionProbes,
    pub previous: VersionProbes,
    pub anchor: VersionProbes,
    pub root_observations: Vec<RootObservation>,
    /// Probes supported in any published version since the current anchor.
    #[serde(default)]
    pub gated_since_anchor: GatedUnion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionRole {
    Candidate,
    Previous,
    Anchor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateReference {
    Previous,
    Anchor,
}

/// Root-probe ΔE of the candidate compared with a reference version's error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RootGateReport {
    pub reference: GateReference,
    pub probes: usize,
    pub median: f64,
    pub median_reference: f64,
    pub median_allowance: f64,
    pub p95: f64,
    pub p95_reference: f64,
    pub p95_allowance: f64,
    pub pass: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<RootContextReport>,
}

/// A gated probe and its computed drift bound.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatedProbe {
    pub probe: ProbeId,
    pub shift: f64,
    pub bound: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SigmaBoundSkip {
    DifferentUncertaintyMethods {
        probe: ProbeId,
        candidate: looklab_model::file::ProbeUncertaintyMethod,
        reference: looklab_model::file::ProbeUncertaintyMethod,
    },
    IncompleteCalibrationCovariance {
        probe: ProbeId,
        candidate: looklab_model::file::CalibrationCovarianceState,
        reference: looklab_model::file::CalibrationCovarianceState,
    },
    IncompleteFitCovariance {
        probe: ProbeId,
        candidate: looklab_model::file::FitCovarianceState,
        reference: looklab_model::file::FitCovarianceState,
    },
    PartlyClipped {
        probe: ProbeId,
        candidate: looklab_model::file::PostCovarianceState,
        reference: looklab_model::file::PostCovarianceState,
    },
    LegacySingleVersionSigma {
        probe: ProbeId,
        method: looklab_model::file::ProbeUncertaintyMethod,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SingleVersionSigmaSource {
    Candidate,
    Reference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingleVersionSigmaBound {
    pub probe: ProbeId,
    pub source: SingleVersionSigmaSource,
}

/// Bounded-drift comparison of the candidate against one reference version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriftGateReport {
    pub reference: GateReference,
    pub floor: f64,
    pub ceiling: f64,
    pub gated: usize,
    /// Gated probes that neither compared version supports, carried by the union.
    pub carried: usize,
    pub allowed_over_bound: usize,
    pub over_ceiling: Vec<GatedProbe>,
    pub over_bound: Vec<GatedProbe>,
    #[serde(default)]
    pub sigma_bound_skips: Vec<SigmaBoundSkip>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub single_version_sigma_bounds: Vec<SingleVersionSigmaBound>,
    pub pre_clip_over_ceiling: Vec<GatedProbe>,
    pub hue_over_ceiling: Vec<GatedProbe>,
    pub p95_ratio: f64,
    pub pass: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "criterion", rename_all = "snake_case")]
pub enum Violation {
    DuplicateProbe {
        role: VersionRole,
        probe: ProbeId,
    },
    MissingProbe {
        role: VersionRole,
        probe: ProbeId,
    },
    InvalidOriginUncertainty {
        role: VersionRole,
        probe: ProbeId,
    },
    RootMedian {
        reference: GateReference,
        value: f64,
        reference_value: f64,
        allowance: f64,
    },
    RootP95 {
        reference: GateReference,
        value: f64,
        reference_value: f64,
        allowance: f64,
    },
    OverCeiling {
        reference: GateReference,
        probe: ProbeId,
        shift: f64,
        ceiling: f64,
    },
    OverBound {
        reference: GateReference,
        probe: ProbeId,
        shift: f64,
        bound: f64,
    },
    PreClipOverCeiling {
        reference: GateReference,
        probe: ProbeId,
        shift: f64,
        ceiling: f64,
    },
    HueOverCeiling {
        reference: GateReference,
        probe: ProbeId,
        shift: f64,
        ceiling: f64,
    },
    TooManyOverBound {
        reference: GateReference,
        count: usize,
        allowed: usize,
    },
    P95Ratio {
        reference: GateReference,
        value: f64,
        limit: f64,
    },
    SupportedToUnsupported {
        probe: ProbeId,
        #[serde(default)]
        sigma: f64,
        #[serde(default)]
        threshold: f64,
    },
    RootContextInsufficient {
        reference: GateReference,
    },
}

/// Which comparison a gate report ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    #[default]
    Release,
    /// A gauge re-anchor release ([docs/02 §2.1]): only root non-regression against the
    /// previous version and support regressions decide `passed`; the drift reports are
    /// recorded, and the candidate is its own anchor.
    ///
    /// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
    ReAnchor,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateReport {
    #[serde(default)]
    pub kind: GateKind,
    pub root_previous: RootGateReport,
    pub root_anchor: RootGateReport,
    pub drift_previous: DriftGateReport,
    pub drift_anchor: DriftGateReport,
    /// Probes that lost support without a σ violation.
    #[serde(default)]
    pub coverage_changes: Vec<ProbeId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partly_clipped_coverage_changes: Vec<ProbeId>,
    pub supported_regressions: Vec<ProbeId>,
    pub violations: Vec<Violation>,
    pub passed: bool,
}

pub fn gate_release(params: &TrustParams, input: &GateInput) -> GateReport {
    gate_release_impl(params, input, None)
}

/// Prospective family-only root comparison against independently bound contexts.
/// The legacy root observations must be empty; they can never substitute for a
/// missing bound case.
pub fn gate_release_bound(
    params: &TrustParams,
    input: &GateInput,
    roots: &BoundRootComparisons,
) -> GateReport {
    gate_release_impl(params, input, Some(roots))
}

fn gate_release_impl(
    params: &TrustParams,
    input: &GateInput,
    bound: Option<&BoundRootComparisons>,
) -> GateReport {
    let mut violations = Vec::new();
    let candidate = index(&input.candidate, VersionRole::Candidate, &mut violations);
    let previous = if bound.is_some_and(|roots| !roots.previous_required) {
        candidate.clone()
    } else {
        index(&input.previous, VersionRole::Previous, &mut violations)
    };
    let anchor = if bound.is_some_and(|roots| !roots.anchor_required) {
        candidate.clone()
    } else {
        index(&input.anchor, VersionRole::Anchor, &mut violations)
    };

    let all_ids: BTreeSet<ProbeId> = candidate
        .keys()
        .chain(previous.keys())
        .chain(anchor.keys())
        .chain(
            input
                .root_observations
                .iter()
                .filter(|_| bound.is_none())
                .map(|observation| &observation.id),
        )
        .cloned()
        .collect();
    for id in &all_ids {
        for (role, map) in [
            (VersionRole::Candidate, &candidate),
            (VersionRole::Previous, &previous),
            (VersionRole::Anchor, &anchor),
        ] {
            if !map.contains_key(id) {
                violations.push(Violation::MissingProbe {
                    role,
                    probe: id.clone(),
                });
            }
        }
    }
    let input_valid = violations.is_empty();

    let (root_previous, root_anchor) = match bound {
        Some(roots) => crate::root_context::compare(
            params,
            roots,
            false,
            input_valid && input.root_observations.is_empty(),
        ),
        None => (
            root_gate(
                params,
                &candidate,
                &previous,
                &anchor,
                &input.root_observations,
                GateReference::Previous,
                input_valid,
            ),
            root_gate(
                params,
                &candidate,
                &previous,
                &anchor,
                &input.root_observations,
                GateReference::Anchor,
                input_valid,
            ),
        ),
    };
    let sticky = input
        .gated_since_anchor
        .for_transition(&input.candidate, &input.previous);
    let drift_previous = drift_gate(
        params,
        &candidate,
        &previous,
        &sticky,
        GateReference::Previous,
        input_valid,
    );
    let drift_anchor = drift_gate(
        params,
        &candidate,
        &anchor,
        &sticky,
        GateReference::Anchor,
        input_valid,
    );

    let (coverage_changes, regressions) =
        support_changes(params, &candidate, &[&previous, &anchor], &sticky);
    let supported_regressions: Vec<ProbeId> = regressions
        .iter()
        .map(|(probe, _, _)| probe.clone())
        .collect();

    collect_root_violations(&root_previous, &mut violations);
    collect_root_violations(&root_anchor, &mut violations);
    collect_drift_violations(&drift_previous, &mut violations);
    collect_drift_violations(&drift_anchor, &mut violations);
    violations.extend(regression_violations(regressions));

    let passed = input_valid
        && root_previous.pass
        && root_anchor.pass
        && drift_previous.pass
        && drift_anchor.pass
        && supported_regressions.is_empty();

    GateReport {
        kind: GateKind::Release,
        root_previous,
        root_anchor,
        drift_previous,
        drift_anchor,
        partly_clipped_coverage_changes: partly_clipped_changes(&coverage_changes, &candidate),
        coverage_changes,
        supported_regressions,
        violations,
        passed,
    }
}

/// The gate of a gauge re-anchor release ([`GateKind::ReAnchor`]). `input.anchor` is
/// ignored.
pub fn gate_reanchor(params: &TrustParams, input: &GateInput) -> GateReport {
    gate_reanchor_impl(params, input, None)
}

/// Bound family-only re-anchor: only the previous release is an active root
/// reference. The new anchor is not a second historical comparison.
pub fn gate_reanchor_bound(
    params: &TrustParams,
    input: &GateInput,
    roots: &BoundRootComparisons,
) -> GateReport {
    gate_reanchor_impl(params, input, Some(roots))
}

fn gate_reanchor_impl(
    params: &TrustParams,
    input: &GateInput,
    bound: Option<&BoundRootComparisons>,
) -> GateReport {
    let mut violations = Vec::new();
    let candidate = index(&input.candidate, VersionRole::Candidate, &mut violations);
    let previous = if bound.is_some_and(|roots| !roots.previous_required) {
        candidate.clone()
    } else {
        index(&input.previous, VersionRole::Previous, &mut violations)
    };
    let all_ids: BTreeSet<ProbeId> = candidate
        .keys()
        .chain(previous.keys())
        .chain(
            input
                .root_observations
                .iter()
                .filter(|_| bound.is_none())
                .map(|observation| &observation.id),
        )
        .cloned()
        .collect();
    for id in &all_ids {
        for (role, map) in [
            (VersionRole::Candidate, &candidate),
            (VersionRole::Previous, &previous),
        ] {
            if !map.contains_key(id) {
                violations.push(Violation::MissingProbe {
                    role,
                    probe: id.clone(),
                });
            }
        }
    }
    let input_valid = violations.is_empty();
    let (root_previous, root_anchor) = match bound {
        Some(roots) => crate::root_context::compare(
            params,
            roots,
            true,
            input_valid && input.root_observations.is_empty(),
        ),
        None => (
            root_gate(
                params,
                &candidate,
                &previous,
                &candidate,
                &input.root_observations,
                GateReference::Previous,
                input_valid,
            ),
            root_gate(
                params,
                &candidate,
                &previous,
                &candidate,
                &input.root_observations,
                GateReference::Anchor,
                input_valid,
            ),
        ),
    };
    let restarted = GatedUnion::at_anchor(&input.candidate);
    let drift_previous = drift_gate(
        params,
        &candidate,
        &previous,
        &restarted,
        GateReference::Previous,
        input_valid,
    );
    let drift_anchor = drift_gate(
        params,
        &candidate,
        &candidate,
        &restarted,
        GateReference::Anchor,
        input_valid,
    );
    let (coverage_changes, regressions) =
        support_changes(params, &candidate, &[&previous], &input.gated_since_anchor);
    let supported_regressions: Vec<ProbeId> = regressions
        .iter()
        .map(|(probe, _, _)| probe.clone())
        .collect();
    collect_root_violations(&root_previous, &mut violations);
    violations.extend(regression_violations(regressions));
    let passed = input_valid && root_previous.pass && supported_regressions.is_empty();
    GateReport {
        kind: GateKind::ReAnchor,
        root_previous,
        root_anchor,
        drift_previous,
        drift_anchor,
        partly_clipped_coverage_changes: partly_clipped_changes(&coverage_changes, &candidate),
        coverage_changes,
        supported_regressions,
        violations,
        passed,
    }
}

type SupportRegression = (ProbeId, f64, f64);

fn support_changes(
    params: &TrustParams,
    candidate: &BTreeMap<ProbeId, &ProbeEstimate>,
    references: &[&BTreeMap<ProbeId, &ProbeEstimate>],
    gated: &GatedUnion,
) -> (Vec<ProbeId>, Vec<SupportRegression>) {
    let mut coverage_changes: BTreeSet<ProbeId> = BTreeSet::new();
    let mut regressions: Vec<SupportRegression> = Vec::new();
    let threshold_scale = 1.0 + params.gate_support_margin;
    for (id, probe) in candidate {
        if probe.supported()
            || !probe.calibration_covariance.is_complete()
            || !probe.fit_covariance.is_complete()
        {
            continue;
        }
        let sigma_reference = references
            .iter()
            .filter_map(|reference| reference.get(id))
            .filter(|estimate| estimate.supported())
            .filter(|estimate| estimate.uncertainty_method == probe.uncertainty_method)
            .map(|estimate| estimate.post_band_sigma())
            .max_by(f64::total_cmp);
        let Some(sigma_reference) = sigma_reference else {
            if gated.contains(id)
                && references.iter().any(|reference| {
                    reference.get(id).is_some_and(|estimate| {
                        estimate.calibration_covariance.is_complete()
                            && estimate.fit_covariance.is_complete()
                            && estimate.uncertainty_method == probe.uncertainty_method
                    })
                })
            {
                coverage_changes.insert(id.clone());
            }
            continue;
        };
        if probe.post_covariance_state == looklab_model::file::PostCovarianceState::PartlyClipped {
            coverage_changes.insert(id.clone());
            continue;
        }
        if !probe.support.sigma {
            let threshold = threshold_scale * sigma_reference;
            let sigma = probe.post_band_sigma();
            if sigma > params.support_sigma_exit && sigma > threshold {
                regressions.push((id.clone(), sigma, threshold));
                continue;
            }
        }
        coverage_changes.insert(id.clone());
    }
    (coverage_changes.into_iter().collect(), regressions)
}

fn partly_clipped_changes(
    coverage_changes: &[ProbeId],
    candidate: &BTreeMap<ProbeId, &ProbeEstimate>,
) -> Vec<ProbeId> {
    coverage_changes
        .iter()
        .filter(|id| {
            candidate[*id].post_covariance_state
                == looklab_model::file::PostCovarianceState::PartlyClipped
        })
        .cloned()
        .collect()
}

fn regression_violations(regressions: Vec<SupportRegression>) -> impl Iterator<Item = Violation> {
    regressions.into_iter().map(
        |(probe, sigma, threshold)| Violation::SupportedToUnsupported {
            probe,
            sigma,
            threshold,
        },
    )
}

fn index<'a>(
    version: &'a VersionProbes,
    role: VersionRole,
    violations: &mut Vec<Violation>,
) -> BTreeMap<ProbeId, &'a ProbeEstimate> {
    let mut map = BTreeMap::new();
    for probe in &version.probes {
        if map.insert(probe.id.clone(), probe).is_some() {
            violations.push(Violation::DuplicateProbe {
                role,
                probe: probe.id.clone(),
            });
        }
        if !probe.origin_sigma_post_clip.is_finite() || probe.origin_sigma_post_clip < 0.0 {
            violations.push(Violation::InvalidOriginUncertainty {
                role,
                probe: probe.id.clone(),
            });
        }
    }
    map
}

pub(crate) fn distance(a: &[f64; 3], b: &[f64; 3]) -> f64 {
    let d0 = a[0] - b[0];
    let d1 = a[1] - b[1];
    let d2 = a[2] - b[2];
    (d0 * d0 + d1 * d1 + d2 * d2).sqrt()
}

pub(crate) fn root_allowances(params: &TrustParams, reference: GateReference) -> (f64, f64) {
    match reference {
        GateReference::Previous => (
            params.gate_root_median_previous,
            params.gate_root_p95_previous,
        ),
        GateReference::Anchor => (params.gate_root_median_anchor, params.gate_root_p95_anchor),
    }
}

fn root_gate(
    params: &TrustParams,
    candidate: &BTreeMap<ProbeId, &ProbeEstimate>,
    previous: &BTreeMap<ProbeId, &ProbeEstimate>,
    anchor: &BTreeMap<ProbeId, &ProbeEstimate>,
    observations: &[RootObservation],
    reference: GateReference,
    input_valid: bool,
) -> RootGateReport {
    let (median_allowance, p95_allowance) = root_allowances(params, reference);

    let mut candidate_errors = Vec::new();
    let mut reference_errors = Vec::new();
    for observation in observations {
        let (Some(candidate_probe), Some(reference_probe)) = (
            candidate.get(&observation.id),
            match reference {
                GateReference::Previous => previous.get(&observation.id),
                GateReference::Anchor => anchor.get(&observation.id),
            },
        ) else {
            continue;
        };
        candidate_errors.push(distance(&candidate_probe.post_clip, &observation.jab));
        reference_errors.push(distance(&reference_probe.post_clip, &observation.jab));
    }

    if observations.is_empty() {
        return RootGateReport {
            reference,
            probes: 0,
            median: 0.0,
            median_reference: 0.0,
            median_allowance,
            p95: 0.0,
            p95_reference: 0.0,
            p95_allowance,
            pass: input_valid,
            context: None,
        };
    }

    let median = quantile(&candidate_errors, 0.5);
    let median_reference = quantile(&reference_errors, 0.5);
    let p95 = quantile(&candidate_errors, 0.95);
    let p95_reference = quantile(&reference_errors, 0.95);
    let pass = input_valid
        && candidate_errors.len() == observations.len()
        && median - median_reference <= median_allowance
        && p95 - p95_reference <= p95_allowance;
    RootGateReport {
        reference,
        probes: candidate_errors.len(),
        median,
        median_reference,
        median_allowance,
        p95,
        p95_reference,
        p95_allowance,
        pass,
        context: None,
    }
}

fn drift_bounds(params: &TrustParams, reference: GateReference) -> (f64, f64) {
    match reference {
        GateReference::Previous => (params.gate_previous_floor, params.gate_previous_ceiling),
        GateReference::Anchor => (params.gate_anchor_floor, params.gate_anchor_ceiling),
    }
}

fn drift_gate(
    params: &TrustParams,
    candidate: &BTreeMap<ProbeId, &ProbeEstimate>,
    reference_probes: &BTreeMap<ProbeId, &ProbeEstimate>,
    sticky: &GatedUnion,
    reference: GateReference,
    input_valid: bool,
) -> DriftGateReport {
    let (floor, ceiling) = drift_bounds(params, reference);
    let ids: BTreeSet<&ProbeId> = candidate.keys().chain(reference_probes.keys()).collect();
    let mut gated = 0usize;
    let mut carried = 0usize;
    let mut over_ceiling = Vec::new();
    let mut over_bound = Vec::new();
    let mut sigma_bound_skips = Vec::new();
    let mut single_version_sigma_bounds = Vec::new();
    let mut pre_clip_over_ceiling = Vec::new();
    let mut hue_over_ceiling = Vec::new();
    let mut ratios = Vec::new();

    for probe_id in ids {
        let (Some(candidate_probe), Some(reference_probe)) =
            (candidate.get(probe_id), reference_probes.get(probe_id))
        else {
            continue;
        };
        let same_method = candidate_probe.uncertainty_method == reference_probe.uncertainty_method;
        let complete = candidate_probe.calibration_covariance.is_complete()
            && reference_probe.calibration_covariance.is_complete();
        let fit_complete = candidate_probe.fit_covariance.is_complete()
            && reference_probe.fit_covariance.is_complete();
        let supported = candidate_probe.supported() || reference_probe.supported();
        let candidate_known = candidate_probe.post_covariance_state
            != looklab_model::file::PostCovarianceState::PartlyClipped;
        let reference_known = reference_probe.post_covariance_state
            != looklab_model::file::PostCovarianceState::PartlyClipped;
        let legacy_single = candidate_known != reference_known
            && same_method
            && candidate_probe.uncertainty_method
                != looklab_model::file::ProbeUncertaintyMethod::Joint;
        let bounded = same_method
            && complete
            && fit_complete
            && (candidate_known || reference_known)
            && !legacy_single
            && (supported || sticky.contains(probe_id));
        if !candidate_known && !reference_known {
            sigma_bound_skips.push(SigmaBoundSkip::PartlyClipped {
                probe: probe_id.clone(),
                candidate: candidate_probe.post_covariance_state,
                reference: reference_probe.post_covariance_state,
            });
        }
        if legacy_single && complete && fit_complete {
            sigma_bound_skips.push(SigmaBoundSkip::LegacySingleVersionSigma {
                probe: probe_id.clone(),
                method: candidate_probe.uncertainty_method,
            });
        }
        if bounded && candidate_known != reference_known {
            single_version_sigma_bounds.push(SingleVersionSigmaBound {
                probe: probe_id.clone(),
                source: if candidate_known {
                    SingleVersionSigmaSource::Candidate
                } else {
                    SingleVersionSigmaSource::Reference
                },
            });
        }
        if !same_method {
            sigma_bound_skips.push(SigmaBoundSkip::DifferentUncertaintyMethods {
                probe: probe_id.clone(),
                candidate: candidate_probe.uncertainty_method,
                reference: reference_probe.uncertainty_method,
            });
        }
        if !complete {
            sigma_bound_skips.push(SigmaBoundSkip::IncompleteCalibrationCovariance {
                probe: probe_id.clone(),
                candidate: candidate_probe.calibration_covariance,
                reference: reference_probe.calibration_covariance,
            });
        }
        if !fit_complete {
            sigma_bound_skips.push(SigmaBoundSkip::IncompleteFitCovariance {
                probe: probe_id.clone(),
                candidate: candidate_probe.fit_covariance,
                reference: reference_probe.fit_covariance,
            });
        }
        if bounded {
            gated += 1;
            if !supported {
                carried += 1;
            }
        }
        let shift = distance(&candidate_probe.post_clip, &reference_probe.post_clip);
        if shift > ceiling {
            over_ceiling.push(GatedProbe {
                probe: probe_id.clone(),
                shift,
                bound: ceiling,
            });
        } else if bounded {
            let conditional_squared = [
                (candidate_probe, candidate_known),
                (reference_probe, reference_known),
            ]
            .into_iter()
            .filter(|(_, known)| *known)
            .map(|(probe, _)| {
                let sigma = probe.post_band_sigma();
                sigma * sigma
            })
            .sum::<f64>();
            let shared_origin = candidate_probe.exposure_origin_set.is_some()
                && candidate_probe.exposure_origin_set == reference_probe.exposure_origin_set;
            let sigma_squared = conditional_squared
                + if shared_origin {
                    0.0
                } else {
                    [
                        (candidate_probe, candidate_known),
                        (reference_probe, reference_known),
                    ]
                    .into_iter()
                    .filter(|(_, known)| *known)
                    .map(|(probe, _)| probe.origin_sigma_post_clip * probe.origin_sigma_post_clip)
                    .sum::<f64>()
                };
            let bound = (params.gate_bound_scale * sigma_squared.sqrt()).clamp(floor, ceiling);
            ratios.push(shift / bound);
            if shift > bound {
                over_bound.push(GatedProbe {
                    probe: probe_id.clone(),
                    shift,
                    bound,
                });
            }
        }

        if !reference_probe.pre_clip_identified {
            continue;
        }
        let pre_clip_lightness = (candidate_probe.pre_clip[0] - reference_probe.pre_clip[0]).abs();
        if pre_clip_lightness > ceiling {
            pre_clip_over_ceiling.push(GatedProbe {
                probe: probe_id.clone(),
                shift: pre_clip_lightness,
                bound: ceiling,
            });
        }
        let hue = hue_drift_ucs(&candidate_probe.pre_clip, &reference_probe.pre_clip);
        if hue > ceiling {
            hue_over_ceiling.push(GatedProbe {
                probe: probe_id.clone(),
                shift: hue,
                bound: ceiling,
            });
        }
    }

    let allowed = (gated as f64 * params.gate_over_bound_fraction).floor() as usize;
    let p95_ratio = if ratios.is_empty() {
        0.0
    } else {
        quantile(&ratios, 0.95)
    };
    let pass = input_valid
        && over_ceiling.is_empty()
        && over_bound.len() <= allowed
        && pre_clip_over_ceiling.is_empty()
        && hue_over_ceiling.is_empty()
        && p95_ratio <= params.gate_p95_ratio;

    DriftGateReport {
        reference,
        floor,
        ceiling,
        gated,
        carried,
        allowed_over_bound: allowed,
        over_ceiling,
        over_bound,
        sigma_bound_skips,
        single_version_sigma_bounds,
        pre_clip_over_ceiling,
        hue_over_ceiling,
        p95_ratio,
        pass,
    }
}

fn collect_root_violations(report: &RootGateReport, violations: &mut Vec<Violation>) {
    if let Some(context) = &report.context {
        match context.status {
            RootComparisonStatus::Insufficient => {
                violations.push(Violation::RootContextInsufficient {
                    reference: report.reference,
                });
                return;
            }
            RootComparisonStatus::NoAdmittedRoots | RootComparisonStatus::NoReference => return,
            RootComparisonStatus::Pass | RootComparisonStatus::Fail => {}
        }
    }
    if report.median - report.median_reference > report.median_allowance {
        violations.push(Violation::RootMedian {
            reference: report.reference,
            value: report.median,
            reference_value: report.median_reference,
            allowance: report.median_allowance,
        });
    }
    if report.p95 - report.p95_reference > report.p95_allowance {
        violations.push(Violation::RootP95 {
            reference: report.reference,
            value: report.p95,
            reference_value: report.p95_reference,
            allowance: report.p95_allowance,
        });
    }
}

fn collect_drift_violations(report: &DriftGateReport, violations: &mut Vec<Violation>) {
    violations.extend(
        report
            .over_ceiling
            .iter()
            .map(|gated| Violation::OverCeiling {
                reference: report.reference,
                probe: gated.probe.clone(),
                shift: gated.shift,
                ceiling: gated.bound,
            }),
    );
    violations.extend(report.over_bound.iter().map(|gated| Violation::OverBound {
        reference: report.reference,
        probe: gated.probe.clone(),
        shift: gated.shift,
        bound: gated.bound,
    }));
    violations.extend(report.pre_clip_over_ceiling.iter().map(|gated| {
        Violation::PreClipOverCeiling {
            reference: report.reference,
            probe: gated.probe.clone(),
            shift: gated.shift,
            ceiling: report.ceiling,
        }
    }));
    violations.extend(
        report
            .hue_over_ceiling
            .iter()
            .map(|gated| Violation::HueOverCeiling {
                reference: report.reference,
                probe: gated.probe.clone(),
                shift: gated.shift,
                ceiling: report.ceiling,
            }),
    );
    if report.over_bound.len() > report.allowed_over_bound {
        violations.push(Violation::TooManyOverBound {
            reference: report.reference,
            count: report.over_bound.len(),
            allowed: report.allowed_over_bound,
        });
    }
    if report.p95_ratio > 1.0 {
        violations.push(Violation::P95Ratio {
            reference: report.reference,
            value: report.p95_ratio,
            limit: 1.0,
        });
    }
}

/// `ΔH_ab = 2·sqrt(C₁·C₂)·sin(Δh/2)`, the CIEDE2000 hue difference
/// (Sharma, Wu & Dalal 2005, eq. 10).
fn hue_drift_ucs(a: &[f64; 3], b: &[f64; 3]) -> f64 {
    let chroma_a = (a[1] * a[1] + a[2] * a[2]).sqrt();
    let chroma_b = (b[1] * b[1] + b[2] * b[2]).sqrt();
    if chroma_a < 1e-9 || chroma_b < 1e-9 {
        return 0.0;
    }
    let mut delta = libm::atan2(a[2], a[1]) - libm::atan2(b[2], b[1]);
    if delta > core::f64::consts::PI {
        delta -= core::f64::consts::TAU;
    } else if delta < -core::f64::consts::PI {
        delta += core::f64::consts::TAU;
    }
    2.0 * (chroma_a * chroma_b).sqrt() * libm::sin(0.5 * delta.abs())
}

/// Nearest-rank for `q > 0.5`; an even-length median is the mean of the two middle values.
pub(crate) fn quantile(values: &[f64], q: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if q <= 0.5 {
        if n.is_multiple_of(2) {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        } else {
            sorted[n / 2]
        }
    } else {
        let rank = (q * n as f64).ceil() as usize;
        sorted[rank.clamp(1, n) - 1]
    }
}

/// Post-clip UCS slope in EV, contracted with the exposure reference sd.
pub fn origin_sigma_post_clip(
    sd: Option<looklab_model::file::ExposureOriginSd>,
    evaluate: impl Fn(f64) -> [f64; 3],
) -> f64 {
    let Some(sd) = sd else { return 0.0 };
    let step = 1e-4;
    let left = evaluate(-step);
    let right = evaluate(step);
    distance(&left, &right) * sd.get() / (2.0 * step)
}

/// Converts an evaluation of the old Look into the candidate's exposure gauge
/// ([docs/02 §2.1]): `L'(XYZ) = L(2^Δξ · XYZ)`.
///
/// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
pub fn convert_exposure_gauge<F>(evaluate: F, delta_xi: f64) -> impl Fn([f64; 3]) -> [f64; 3]
where
    F: Fn([f64; 3]) -> [f64; 3],
{
    let scale = libm::pow(2.0, delta_xi);
    move |xyz: [f64; 3]| evaluate([xyz[0] * scale, xyz[1] * scale, xyz[2] * scale])
}

/// True when the probe's rescaled exposure leaves the Look input clamp.
pub fn exposure_gauge_excluded(s: f64, delta_xi: f64) -> bool {
    let shifted = s + delta_xi;
    shifted > EXPOSURE_MAX || shifted < EXPOSURE_MIN
}
