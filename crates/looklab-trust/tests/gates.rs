// SPDX-License-Identifier: AGPL-3.0-or-later
//! Release gates against the previous version, the anchor and the root observations.

use looklab_model::ProbeId;
use looklab_trust::{
    GateInput, GateKind, GateReference, GatedUnion, ProbeEstimate, ProbeSupport, RootObservation,
    TrustParams, VersionProbes, Violation, convert_exposure_gauge, exposure_gauge_excluded,
    gate_reanchor, gate_release,
};

/// Published post-clip σ enter threshold, used only to keep fixture flags consistent.
const SUPPORT_SIGMA: f64 = 1.5;

const PREVIOUS_FLOOR: f64 = 0.75;
const PREVIOUS_CEILING: f64 = 2.0;
const ANCHOR_FLOOR: f64 = 1.0;
const ANCHOR_CEILING: f64 = 3.0;

#[derive(Clone, Copy, Debug)]
enum Cause {
    Sigma,
    Density,
    Clusters,
    Bias,
    Evidence,
}

fn supported_flags() -> ProbeSupport {
    ProbeSupport {
        sigma: true,
        density: true,
        clusters: true,
        bias: true,
        evidence: true,
    }
}

fn probe(id: usize, jab: [f64; 3], sigma: f64) -> ProbeEstimate {
    ProbeEstimate {
        uncertainty_method: Default::default(),
        calibration_covariance: Default::default(),
        fit_covariance: Default::default(),
        band_factor: Default::default(),
        sampling_covariance: Default::default(),
        post_covariance_state: Default::default(),
        id: ProbeId::new(format!("p{id}")),
        pre_clip: jab,
        sigma_pre_clip: sigma,
        post_clip: jab,
        sigma_post_clip: sigma,
        origin_sigma_post_clip: 0.0,
        exposure_origin_set: None,
        bias_de: 0.0,
        support: ProbeSupport {
            sigma: sigma <= SUPPORT_SIGMA,
            ..supported_flags()
        },
        pre_clip_identified: true,
    }
}

fn with_sigma(probe: &ProbeEstimate, sigma: f64) -> ProbeEstimate {
    let mut estimate = probe.clone();
    estimate.sigma_post_clip = sigma;
    estimate.support.sigma = sigma <= SUPPORT_SIGMA;
    estimate
}

fn unsupported(probe: &ProbeEstimate, cause: Cause) -> ProbeEstimate {
    let mut estimate = probe.clone();
    match cause {
        Cause::Sigma => {
            estimate.sigma_post_clip = 2.0;
            estimate.support.sigma = false;
        }
        Cause::Density => estimate.support.density = false,
        Cause::Clusters => estimate.support.clusters = false,
        Cause::Bias => {
            estimate.bias_de = 1.0;
            estimate.support.bias = false;
        }
        Cause::Evidence => estimate.support.evidence = false,
    }
    estimate
}

fn observation(id: usize, jab: [f64; 3]) -> RootObservation {
    RootObservation {
        id: ProbeId::new(format!("p{id}")),
        jab,
    }
}

fn gate_params() -> TrustParams {
    TrustParams {
        gate_bound_scale: 2.0,
        gate_previous_floor: PREVIOUS_FLOOR,
        gate_previous_ceiling: PREVIOUS_CEILING,
        gate_anchor_floor: ANCHOR_FLOOR,
        gate_anchor_ceiling: ANCHOR_CEILING,
        gate_over_bound_fraction: 0.02,
        gate_p95_ratio: 1.0,
        gate_support_margin: 0.1,
        support_sigma_exit: 1.65,
        ..TrustParams::default()
    }
}

/// 100 probes; the first ten carry root observations at `[50, 0, 0]`.
fn baseline() -> GateInput {
    let probes = (0..100)
        .map(|index| probe(index, [50.0, 0.0, 0.0], 0.2))
        .collect::<Vec<_>>();
    GateInput {
        candidate: VersionProbes {
            probes: probes.clone(),
        },
        previous: VersionProbes {
            probes: probes.clone(),
        },
        anchor: VersionProbes { probes },
        root_observations: (0..10)
            .map(|index| observation(index, [50.0, 0.0, 0.0]))
            .collect(),
        gated_since_anchor: GatedUnion::default(),
    }
}

fn with_shift(mut input: GateInput, indices: &[usize], shift: f64) -> GateInput {
    for index in indices {
        input.candidate.probes[*index].pre_clip = [50.0 + shift, 0.0, 0.0];
        input.candidate.probes[*index].post_clip = [50.0 + shift, 0.0, 0.0];
    }
    input
}

fn violations_contain(
    report: &looklab_trust::GateReport,
    matcher: impl Fn(&Violation) -> bool,
) -> bool {
    report.violations.iter().any(matcher)
}

#[test]
fn different_methods_skip_sigma_bounds_but_not_the_ceiling() {
    use looklab_model::file::ProbeUncertaintyMethod;
    use looklab_trust::gates::SigmaBoundSkip;

    let indices: Vec<_> = (20..100).collect();
    let mut input = with_shift(baseline(), &indices, 1.2);
    assert!(!gate_release(&gate_params(), &input).passed);
    for probe in &mut input.candidate.probes {
        probe.uncertainty_method = ProbeUncertaintyMethod::Joint;
    }
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 2.8);
    input.gated_since_anchor = GatedUnion::at_anchor(&input.anchor);
    let report = gate_release(&gate_params(), &input);
    assert!(report.passed);
    assert!(report.supported_regressions.is_empty());
    assert!(report.drift_previous.over_bound.is_empty());
    assert!(report.drift_previous.sigma_bound_skips.contains(
        &SigmaBoundSkip::DifferentUncertaintyMethods {
            probe: ProbeId::new("p50"),
            candidate: ProbeUncertaintyMethod::Joint,
            reference: ProbeUncertaintyMethod::ConditionalRidge,
        }
    ));
    let input = with_shift(input, &[50], 2.5);
    assert!(!gate_release(&gate_params(), &input).passed);
}

#[test]
fn partly_clipped_probe_uses_the_available_sigma_and_retains_the_ceiling() {
    use looklab_model::file::{
        CalibrationCovarianceState, PostCovarianceState, ProbeUncertaintyMethod,
    };
    use looklab_trust::gates::{SigmaBoundSkip, SingleVersionSigmaBound, SingleVersionSigmaSource};

    let mut input = with_shift(baseline(), &[50], 1.2);
    let id = ProbeId::new("p50");
    input.candidate.probes[50].post_covariance_state = PostCovarianceState::PartlyClipped;
    input.candidate.probes[50].sigma_post_clip = 1e15;
    input.candidate.probes[50].support.sigma = false;
    let report = gate_release(&gate_params(), &input);
    assert!(report.drift_previous.sigma_bound_skips.contains(
        &SigmaBoundSkip::LegacySingleVersionSigma {
            probe: id.clone(),
            method: ProbeUncertaintyMethod::ConditionalRidge,
        }
    ));
    for version in [&mut input.candidate, &mut input.previous, &mut input.anchor] {
        version.probes[50].uncertainty_method = ProbeUncertaintyMethod::Joint;
    }
    assert!(!input.candidate.probes[50].supported());
    input.gated_since_anchor = GatedUnion::at_anchor(&input.anchor);
    let report = gate_release(&gate_params(), &input);
    assert_eq!(report.drift_previous.over_bound[0].probe, id);
    assert!(report.supported_regressions.is_empty());
    assert!(report.partly_clipped_coverage_changes.contains(&id));
    assert!(
        report
            .drift_previous
            .single_version_sigma_bounds
            .contains(&SingleVersionSigmaBound {
                probe: id.clone(),
                source: SingleVersionSigmaSource::Reference,
            })
    );

    input.previous.probes[50].post_covariance_state = PostCovarianceState::PartlyClipped;
    input.previous.probes[50].sigma_post_clip = 1e15;
    let report = gate_release(&gate_params(), &input);
    assert!(report.drift_previous.over_bound.is_empty());
    assert!(
        report
            .drift_previous
            .sigma_bound_skips
            .contains(&SigmaBoundSkip::PartlyClipped {
                probe: id.clone(),
                candidate: PostCovarianceState::PartlyClipped,
                reference: PostCovarianceState::PartlyClipped,
            })
    );
    let report = gate_release(&gate_params(), &with_shift(input.clone(), &[50], 2.5));
    assert!(!report.drift_previous.over_ceiling.is_empty());

    input.candidate.probes[50].post_covariance_state = PostCovarianceState::Estimated;
    input.candidate.probes[50].sigma_post_clip = 0.2;
    input.candidate.probes[50].support.sigma = true;
    let report = gate_release(&gate_params(), &input);
    assert!(
        report
            .drift_previous
            .single_version_sigma_bounds
            .contains(&SingleVersionSigmaBound {
                probe: id.clone(),
                source: SingleVersionSigmaSource::Candidate,
            })
    );
    assert_eq!(report.drift_previous.over_bound[0].probe, id);
    input.previous.probes[50].calibration_covariance = CalibrationCovarianceState::PartialDelta;
    let report = gate_release(&gate_params(), &input);
    assert!(report.drift_previous.single_version_sigma_bounds.is_empty());
    assert!(report.drift_previous.over_bound.is_empty());
}

#[test]
fn method_transition_drops_the_changed_probe_from_persisted_sticky_support() {
    use looklab_model::file::ProbeUncertaintyMethod;
    let mut input = baseline();
    let historical = GatedUnion::at_anchor(&input.previous);
    input.candidate.probes[50] = unsupported(&input.candidate.probes[50], Cause::Density);
    input.candidate.probes[50].uncertainty_method = ProbeUncertaintyMethod::Joint;
    let mut published = historical.for_transition(&input.candidate, &input.previous);
    published.include(&input.candidate);
    assert!(!published.contains(&ProbeId::new("p50")));
    assert!(published.contains(&ProbeId::new("p49")));
}

#[test]
fn incomplete_calibration_is_a_lower_bound_not_a_sigma_gate() {
    use looklab_model::file::{CalibrationCovarianceState, ProbeUncertaintyMethod};
    use looklab_trust::gates::SigmaBoundSkip;

    let indices: Vec<_> = (20..100).collect();
    let mut input = with_shift(baseline(), &indices, 1.2);
    for version in [&mut input.candidate, &mut input.previous, &mut input.anchor] {
        for probe in &mut version.probes {
            probe.uncertainty_method = ProbeUncertaintyMethod::Joint;
        }
    }
    for probe in &mut input.candidate.probes {
        probe.calibration_covariance = CalibrationCovarianceState::PartialDelta;
    }
    assert!(!input.candidate.probes[50].supported());
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 2.8);
    let report = gate_release(&gate_params(), &input);
    assert!(report.passed);
    assert!(report.supported_regressions.is_empty());
    assert!(report.drift_previous.sigma_bound_skips.contains(
        &SigmaBoundSkip::IncompleteCalibrationCovariance {
            probe: ProbeId::new("p50"),
            candidate: CalibrationCovarianceState::PartialDelta,
            reference: CalibrationCovarianceState::Complete,
        }
    ));
}

#[test]
fn single_cluster_lower_bound_never_establishes_support_or_sigma_drift() {
    use looklab_model::file::FitCovarianceState;
    use looklab_trust::gates::SigmaBoundSkip;
    let indices: Vec<_> = (20..100).collect();
    let mut input = with_shift(baseline(), &indices, 1.2);
    for probe in &mut input.candidate.probes {
        probe.fit_covariance = FitCovarianceState::SingleCluster;
    }
    assert!(!input.candidate.probes[50].supported());
    let report = gate_release(&gate_params(), &input);
    assert!(report.passed);
    assert!(report.supported_regressions.is_empty());
    assert!(report.drift_previous.sigma_bound_skips.contains(
        &SigmaBoundSkip::IncompleteFitCovariance {
            probe: ProbeId::new("p50"),
            candidate: FitCovarianceState::SingleCluster,
            reference: FitCovarianceState::Estimated,
        }
    ));
}

#[test]
fn sampling_only_band_preserves_drift_bound() {
    use looklab_model::file::{BandFactor, ProbeSamplingCovariance};
    let mut input = with_shift(baseline(), &[50], 1.2);
    let mut old = input.clone();
    for (probe, old, factor, sample, prior) in [
        (
            &mut input.candidate.probes[50],
            &mut old.candidate.probes[50],
            2.0_f64,
            0.0225_f64,
            0.04_f64,
        ),
        (
            &mut input.previous.probes[50],
            &mut old.previous.probes[50],
            3.0_f64,
            0.01_f64,
            0.04_f64,
        ),
    ] {
        probe.sigma_post_clip = (sample + prior).sqrt();
        probe.band_factor = BandFactor::new(factor).unwrap();
        probe.sampling_covariance = ProbeSamplingCovariance {
            post: [[sample, 0.0, 0.0], [0.0; 3], [0.0; 3]],
            ..Default::default()
        };
        old.sigma_post_clip = (sample * factor * factor + prior).sqrt();
    }
    let corrected = gate_release(&gate_params(), &input);
    let folded = gate_release(&gate_params(), &old);
    let a = &corrected.drift_previous.over_bound[0];
    let b = &folded.drift_previous.over_bound[0];
    assert_eq!(a.probe, b.probe);
    assert!((a.bound - b.bound).abs() < 1e-12);
}

#[test]
fn legacy_probe_keeps_sigma_and_reports_conditional_ridge() {
    let mut value = serde_json::to_value(probe(50, [50.0, 0.0, 0.0], 0.2)).unwrap();
    value.as_object_mut().unwrap().remove("uncertainty_method");
    value
        .as_object_mut()
        .unwrap()
        .remove("calibration_covariance");
    let estimate: ProbeEstimate = serde_json::from_value(value).unwrap();
    assert_eq!(
        estimate.uncertainty_method,
        looklab_model::file::ProbeUncertaintyMethod::ConditionalRidge
    );
    assert_eq!(estimate.sigma_post_clip, 0.2);
    assert_eq!(estimate.sigma_pre_clip, 0.2);
}

#[test]
fn independent_exposure_references_expand_both_drift_bounds() {
    use looklab_model::file::{ExposureOriginSd, ExposureOriginSetId};
    use looklab_trust::gates::origin_sigma_post_clip;

    let mut input = with_shift(baseline(), &(10..100).collect::<Vec<_>>(), 1.2);
    let without = gate_release(&gate_params(), &input);
    assert!(!without.drift_previous.pass && !without.drift_anchor.pass);

    let sd = ExposureOriginSd::checked(0.25);
    for version in [&mut input.candidate, &mut input.previous, &mut input.anchor] {
        for probe in &mut version.probes {
            probe.origin_sigma_post_clip =
                origin_sigma_post_clip(sd, |ev| [50.0 + 2.0 * ev, 0.0, 0.0]);
        }
    }
    let with = gate_release(&gate_params(), &input);
    assert!(with.passed, "{:?}", with.violations);

    let same = Some(ExposureOriginSetId::from_digest([1; 32]));
    for probe in &mut input.candidate.probes {
        probe.exposure_origin_set = same;
    }
    for probe in &mut input.previous.probes {
        probe.exposure_origin_set = same;
    }
    for probe in &mut input.anchor.probes {
        probe.exposure_origin_set = Some(ExposureOriginSetId::from_digest([2; 32]));
    }
    let shared = gate_release(&gate_params(), &input);
    assert!(!shared.drift_previous.pass && shared.drift_anchor.pass);

    for probe in &mut input.anchor.probes {
        probe.exposure_origin_set = same;
    }
    let shared = gate_release(&gate_params(), &input);
    assert!(!shared.drift_previous.pass && !shared.drift_anchor.pass);
}

#[test]
fn a_reanchor_release_may_move_every_unrooted_probe() {
    use looklab_model::file::{PostCovarianceState, ProbeUncertaintyMethod};

    let unrooted: Vec<usize> = (10..100).collect();
    let mut input = with_shift(baseline(), &unrooted, 3.5);
    input.candidate.probes[50].uncertainty_method = ProbeUncertaintyMethod::Joint;
    input.candidate.probes[50].post_covariance_state = PostCovarianceState::PartlyClipped;
    input.candidate.probes[50].support.sigma = false;
    let ordinary = gate_release(&gate_params(), &input);
    assert!(!ordinary.passed);
    assert!(violations_contain(&ordinary, |violation| matches!(
        violation,
        Violation::OverCeiling {
            reference: GateReference::Previous,
            probe,
            ..
        } if probe == &ProbeId::new("p50")
    )));
    let report = gate_reanchor(&gate_params(), &input);
    assert_eq!(report.kind, GateKind::ReAnchor);
    assert!(report.passed, "{:?}", report.violations);
    assert!(report.violations.is_empty());
    assert!(!report.drift_previous.pass);
    assert!(!report.drift_previous.over_ceiling.is_empty());
    assert!(!report.drift_previous.pre_clip_over_ceiling.is_empty());
    assert!(report.drift_anchor.pass);
}

#[test]
fn a_reanchor_release_holds_when_root_data_regresses() {
    let rooted: Vec<usize> = (0..10).collect();
    let report = gate_reanchor(&gate_params(), &with_shift(baseline(), &rooted, 3.5));
    assert!(!report.passed);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::RootMedian {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn unchanged_versions_pass_every_gate() {
    let report = gate_release(&TrustParams::default(), &baseline());
    assert!(report.passed, "{:?}", report.violations);
    assert_eq!(report.root_previous.probes, 10);
    assert_eq!(report.drift_previous.gated, 100);
}

#[test]
fn root_median_rise_fails_the_previous_comparison() {
    let input = with_shift(baseline(), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], 0.4);
    let report = gate_release(&TrustParams::default(), &input);

    assert!((report.root_previous.median - 0.4).abs() < 1e-12);
    assert!(!report.root_previous.pass);
    assert!(report.root_anchor.pass);
    assert!(report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::RootMedian {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn root_p95_rise_fails_even_with_a_flat_median() {
    let input = with_shift(baseline(), &[0, 1], 2.0);
    let report = gate_release(&TrustParams::default(), &input);

    assert!((report.root_previous.median).abs() < 1e-12);
    assert!((report.root_previous.p95 - 2.0).abs() < 1e-12);
    assert!(!report.root_previous.pass);
    assert!(!report.root_anchor.pass);
    assert!(report.drift_previous.pass);
}

#[test]
fn root_error_is_measured_against_the_observations() {
    let mut input = baseline();
    input.root_observations = (0..10)
        .map(|index| observation(index, [51.0, 0.0, 0.0]))
        .collect();
    for version in [&mut input.candidate, &mut input.previous, &mut input.anchor] {
        for probe in &mut version.probes {
            probe.sigma_post_clip = 0.3;
        }
    }
    for probe in &mut input.previous.probes {
        probe.post_clip = [50.4, 0.0, 0.0];
    }
    for probe in &mut input.anchor.probes {
        probe.post_clip = [50.0, 0.0, 0.0];
    }
    for probe in &mut input.candidate.probes {
        probe.post_clip = [49.6, 0.0, 0.0];
    }

    let report = gate_release(&TrustParams::default(), &input);
    assert!((report.root_previous.median - 1.4).abs() < 1e-12);
    assert!((report.root_previous.median_reference - 0.6).abs() < 1e-12);
    assert!(!report.root_previous.pass);
    assert!(report.drift_previous.pass);
}

#[test]
fn a_root_improvement_passes_even_though_the_anchor_is_farther() {
    let mut input = baseline();
    input.root_observations = (0..10)
        .map(|index| observation(index, [51.0, 0.0, 0.0]))
        .collect();
    for probe in &mut input.previous.probes {
        probe.post_clip = [50.4, 0.0, 0.0];
    }
    for probe in &mut input.anchor.probes {
        probe.post_clip = [50.0, 0.0, 0.0];
    }
    for probe in &mut input.candidate.probes {
        probe.post_clip = [51.0, 0.0, 0.0];
    }

    let report = gate_release(&TrustParams::default(), &input);
    assert!(report.root_previous.pass);
    assert!(report.root_anchor.pass);
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn drift_above_the_previous_ceiling_fails() {
    let input = with_shift(baseline(), &[50], 2.5);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!report.drift_previous.pass);
    assert_eq!(report.drift_previous.over_ceiling.len(), 1);
    assert_eq!(
        report.drift_previous.over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert!(report.root_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::OverCeiling {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn cumulative_drift_within_each_previous_bound_fails_at_the_anchor_ceiling() {
    let base = baseline();
    let anchor = base.anchor;
    let mut previous = base.previous;
    let step = 0.5;

    for release in 0..10 {
        let mut candidate = previous.clone();
        candidate.probes[50].post_clip[0] += step;
        let report = gate_release(
            &gate_params(),
            &GateInput {
                candidate: candidate.clone(),
                previous: previous.clone(),
                anchor: anchor.clone(),
                root_observations: Vec::new(),
                gated_since_anchor: GatedUnion::default(),
            },
        );
        let cumulative = step * (release + 1) as f64;
        assert!(
            report.drift_previous.pass,
            "release {release}: previous comparison failed: {:?}",
            report.drift_previous
        );
        if cumulative <= ANCHOR_CEILING {
            assert!(
                report.passed,
                "release {release}: cumulative {cumulative} should pass: {:?}",
                report.violations
            );
            assert!(report.drift_anchor.over_ceiling.is_empty());
        } else {
            assert!(
                !report.passed,
                "release {release}: cumulative {cumulative} should fail"
            );
            assert_eq!(report.drift_anchor.over_ceiling.len(), 1);
            let gated = &report.drift_anchor.over_ceiling[0];
            assert_eq!(gated.probe, ProbeId::new("p50"));
            assert!((gated.shift - cumulative).abs() < 1e-12);
            assert!(violations_contain(&report, |violation| matches!(
                violation,
                Violation::OverCeiling {
                    reference: GateReference::Anchor,
                    probe,
                    shift,
                    ceiling,
                } if probe == &ProbeId::new("p50")
                    && (*shift - cumulative).abs() < 1e-12
                    && (*ceiling - ANCHOR_CEILING).abs() < 1e-12
            )));
        }
        previous = candidate;
    }
}

#[test]
fn a_concentrated_shift_inside_the_previous_allowance_fails_the_anchor_ceiling() {
    let mut input = baseline();
    input.root_observations.clear();
    input.previous.probes[50].post_clip = [52.0, 0.0, 0.0];
    input.candidate.probes[50].post_clip = [53.5, 0.0, 0.0];

    let report = gate_release(&gate_params(), &input);

    let expected_shift = ANCHOR_CEILING + 0.5;
    assert!(report.drift_previous.pass, "{:?}", report.drift_previous);
    assert!(!report.drift_anchor.pass);
    assert_eq!(report.drift_anchor.over_ceiling.len(), 1);
    let gated = &report.drift_anchor.over_ceiling[0];
    assert_eq!(gated.probe, ProbeId::new("p50"));
    assert!((gated.shift - expected_shift).abs() < 1e-12);
    assert!((gated.bound - ANCHOR_CEILING).abs() < 1e-12);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::OverCeiling {
            reference: GateReference::Anchor,
            probe,
            shift,
            ceiling,
        } if probe == &ProbeId::new("p50")
            && (*shift - expected_shift).abs() < 1e-12
            && (*ceiling - ANCHOR_CEILING).abs() < 1e-12
    )));
}

#[test]
fn two_percent_of_gated_probes_may_exceed_their_bound() {
    let input = with_shift(baseline(), &[10, 11], 1.0);
    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.drift_previous.allowed_over_bound, 2);
    assert_eq!(report.drift_previous.over_bound.len(), 2);
    assert!(report.drift_previous.pass);

    let input = with_shift(baseline(), &[10, 11, 12], 1.0);
    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.drift_previous.over_bound.len(), 3);
    assert!(!report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::TooManyOverBound {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn p95_ratio_above_one_fails() {
    let input = with_shift(baseline(), &[10, 11, 12, 13, 14, 15, 16, 17, 18, 19], 1.0);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(report.drift_previous.p95_ratio > 1.0);
    assert!(!report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::P95Ratio {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn a_sigma_jump_that_loses_support_fails() {
    let mut input = baseline();
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 2.8);
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[50] = with_sigma(&version.probes[50], 0.7);
    }
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!report.passed);
    assert_eq!(report.supported_regressions, vec![ProbeId::new("p50")]);
    assert!(report.coverage_changes.is_empty());
    assert!(report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { probe, .. } if probe == &ProbeId::new("p50")
    )));
}

#[test]
fn a_legacy_support_record_without_evidence_stays_supported() {
    let mut value = serde_json::to_value(probe(50, [50.0, 0.0, 0.0], 0.2)).expect("probe json");
    value["support"]
        .as_object_mut()
        .expect("support object")
        .remove("evidence");
    let legacy: ProbeEstimate = serde_json::from_value(value).expect("legacy probe");
    assert!(legacy.support.evidence);
    assert!(legacy.supported());

    let mut input = baseline();
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 2.8);
    input.previous.probes[50] = legacy.clone();
    input.anchor.probes[50] = legacy;
    let report = gate_release(&TrustParams::default(), &input);

    assert_eq!(report.supported_regressions, vec![ProbeId::new("p50")]);
    assert!(report.coverage_changes.is_empty());
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { probe, .. } if probe == &ProbeId::new("p50")
    )));
}

#[test]
fn a_probe_supported_only_in_the_anchor_still_fails_when_it_loses_support() {
    let mut input = baseline();
    input.previous.probes[50] = with_sigma(&input.previous.probes[50], 2.0);
    input.anchor.probes[50] = with_sigma(&input.anchor.probes[50], 0.7);
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 2.8);

    let report = gate_release(&gate_params(), &input);

    assert_eq!(report.supported_regressions, vec![ProbeId::new("p50")]);
    assert!(!report.passed);
    assert!(report.coverage_changes.is_empty());
    assert!(report.drift_previous.pass);
    assert!(report.drift_anchor.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { probe, .. } if probe == &ProbeId::new("p50")
    )));
}

#[test]
fn a_sigma_rise_to_the_exit_threshold_is_a_coverage_change() {
    let mut input = baseline();
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 1.65);
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[50] = with_sigma(&version.probes[50], 0.7);
    }
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!input.candidate.probes[50].supported());
    assert_eq!(report.coverage_changes, vec![ProbeId::new("p50")]);
    assert!(report.supported_regressions.is_empty());
    assert!(!violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { .. }
    )));
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn sigma_jitter_at_the_support_threshold_passes() {
    let mut input = baseline();
    input.candidate.probes[50] = with_sigma(&input.candidate.probes[50], 1.52);
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[50] = with_sigma(&version.probes[50], 1.47);
    }
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!input.candidate.probes[50].supported());
    assert!(report.supported_regressions.is_empty());
    assert!(!violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { .. }
    )));
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn an_evidence_only_support_loss_is_a_coverage_change() {
    let mut input = baseline();
    input.candidate.probes[50] = unsupported(&input.candidate.probes[50], Cause::Evidence);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!input.candidate.probes[50].supported());
    assert!(input.candidate.probes[50].support.sigma);
    assert_eq!(report.coverage_changes, vec![ProbeId::new("p50")]);
    assert!(report.supported_regressions.is_empty());
    assert!(!violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { .. }
    )));
    assert!(report.drift_previous.pass);
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn a_density_only_support_loss_is_a_coverage_change() {
    let mut input = baseline();
    input.candidate.probes[50] = unsupported(&input.candidate.probes[50], Cause::Density);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!input.candidate.probes[50].supported());
    assert_eq!(report.coverage_changes, vec![ProbeId::new("p50")]);
    assert!(report.supported_regressions.is_empty());
    assert!(!violations_contain(&report, |violation| matches!(
        violation,
        Violation::SupportedToUnsupported { .. }
    )));
    assert!(report.drift_previous.pass);
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn a_bias_only_support_loss_is_a_coverage_change() {
    let mut input = baseline();
    input.candidate.probes[50] = unsupported(&input.candidate.probes[50], Cause::Bias);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!input.candidate.probes[50].supported());
    assert_eq!(report.coverage_changes, vec![ProbeId::new("p50")]);
    assert!(report.supported_regressions.is_empty());
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn the_sticky_union_keeps_every_lost_probe_gated_until_re_anchor() {
    for cause in [
        Cause::Sigma,
        Cause::Density,
        Cause::Clusters,
        Cause::Bias,
        Cause::Evidence,
    ] {
        let mut input = baseline();
        let supported = input.previous.probes[50].clone();
        let mut history = VersionProbes::default();
        history.probes.push(supported.clone());

        input.previous.probes[50] = unsupported(&supported, cause);
        input.anchor.probes[50] = unsupported(&supported, cause);
        input.candidate.probes[50] = unsupported(&supported, cause);
        input.candidate.probes[50].post_clip = [51.0, 0.0, 0.0];

        let report = gate_release(&TrustParams::default(), &input);
        assert_eq!(report.drift_previous.gated, 99, "{cause:?}");
        assert!(report.drift_previous.over_bound.is_empty(), "{cause:?}");
        assert!(report.supported_regressions.is_empty(), "{cause:?}");

        input.gated_since_anchor.include(&history);
        let report = gate_release(&TrustParams::default(), &input);
        assert_eq!(report.drift_previous.gated, 100, "{cause:?}");
        assert_eq!(report.drift_previous.carried, 1, "{cause:?}");
        // A σ at the support ceiling puts b_p at C, so only the ceiling bounds it.
        if !matches!(cause, Cause::Sigma) {
            assert_eq!(
                report.drift_previous.over_bound[0].probe,
                ProbeId::new("p50"),
                "{cause:?}"
            );
        }
        assert!(report.supported_regressions.is_empty(), "{cause:?}");

        input.gated_since_anchor = GatedUnion::at_anchor(&input.anchor);
        let report = gate_release(&TrustParams::default(), &input);
        assert_eq!(report.drift_previous.gated, 99, "{cause:?}");
        assert!(report.drift_previous.over_bound.is_empty(), "{cause:?}");
    }
}

#[test]
fn a_union_carried_probe_that_loses_support_is_reported_as_a_coverage_change() {
    let mut input = baseline();
    let supported = input.previous.probes[50].clone();
    let mut history = VersionProbes::default();
    history.probes.push(supported.clone());

    input.previous.probes[50] = unsupported(&supported, Cause::Density);
    input.anchor.probes[50] = unsupported(&supported, Cause::Density);
    input.candidate.probes[50] = unsupported(&supported, Cause::Density);
    input.gated_since_anchor.include(&history);

    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.coverage_changes, vec![ProbeId::new("p50")]);
    assert!(report.supported_regressions.is_empty());
    assert_eq!(report.drift_previous.carried, 1);
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn the_ceilings_apply_to_probes_outside_the_union() {
    let mut input = baseline();
    for index in [50, 51, 52] {
        let probe = unsupported(&input.previous.probes[index], Cause::Density);
        input.previous.probes[index] = probe.clone();
        input.anchor.probes[index] = probe.clone();
        input.candidate.probes[index] = probe;
    }
    input.candidate.probes[50].post_clip = [52.5, 0.0, 0.0];
    input.candidate.probes[51].pre_clip = [52.5, 0.0, 0.0];
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[52].pre_clip = [50.0, 40.0, 0.0];
    }
    input.candidate.probes[52].pre_clip = [50.0, 34.641_016_151_377_54, 20.0];

    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.drift_previous.gated, 97);
    assert!(report.drift_previous.over_bound.is_empty());
    assert_eq!(
        report.drift_previous.over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert_eq!(
        report.drift_previous.pre_clip_over_ceiling[0].probe,
        ProbeId::new("p51")
    );
    assert_eq!(
        report.drift_previous.hue_over_ceiling[0].probe,
        ProbeId::new("p52")
    );
    assert!(report.coverage_changes.is_empty());
    assert!(!report.passed);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::OverCeiling {
            reference: GateReference::Previous,
            probe,
            ..
        } if probe == &ProbeId::new("p50")
    )));
}

#[test]
fn a_candidate_cannot_exempt_itself_from_the_pre_clip_ceilings() {
    let mut input = baseline();
    input.candidate.probes[50].pre_clip = [52.5, 0.0, 0.0];
    input.candidate.probes[50].pre_clip_identified = false;
    let report = gate_release(&TrustParams::default(), &input);

    assert_eq!(
        report.drift_previous.pre_clip_over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert!(!report.drift_previous.pass);

    let mut input = baseline();
    input.previous.probes[50].pre_clip_identified = false;
    input.anchor.probes[50].pre_clip_identified = false;
    input.candidate.probes[50].pre_clip = [52.5, 0.0, 0.0];
    let report = gate_release(&TrustParams::default(), &input);
    assert!(report.drift_previous.pre_clip_over_ceiling.is_empty());
    assert!(report.drift_anchor.pre_clip_over_ceiling.is_empty());
}

#[test]
fn an_unidentified_pre_clip_skips_the_pre_clip_ceilings() {
    let mut input = baseline();
    for index in [50, 51, 52] {
        for version in [&mut input.candidate, &mut input.previous, &mut input.anchor] {
            version.probes[index].pre_clip_identified = false;
        }
    }
    input.candidate.probes[50].post_clip = [52.5, 0.0, 0.0];
    input.candidate.probes[51].pre_clip = [52.5, 0.0, 0.0];
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[52].pre_clip = [50.0, 40.0, 0.0];
    }
    input.candidate.probes[52].pre_clip = [50.0, 34.641_016_151_377_54, 20.0];

    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(
        report.drift_previous.over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert!(report.drift_previous.pre_clip_over_ceiling.is_empty());
    assert!(report.drift_previous.hue_over_ceiling.is_empty());
    assert!(!report.drift_previous.pass);
}

#[test]
fn pre_clip_drift_past_the_ceiling_fails_with_a_small_post_clip_shift() {
    let mut input = baseline();
    input.candidate.probes[50].pre_clip = [52.5, 0.0, 0.0];
    let report = gate_release(&TrustParams::default(), &input);

    assert!(report.drift_previous.over_ceiling.is_empty());
    assert_eq!(
        report.drift_previous.pre_clip_over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert!(!report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::PreClipOverCeiling {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn hue_drift_past_the_ceiling_fails_within_the_post_clip_bound() {
    let mut input = baseline();
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[50].pre_clip = [50.0, 40.0, 0.0];
    }
    input.candidate.probes[50].pre_clip = [50.0, 40.0, 0.0];
    // 30° of hue rotation at chroma 40: `ΔH_ab ≈ 20.7`, far past C = 2.
    input.candidate.probes[50].pre_clip = [50.0, 34.641_016_151_377_54, 20.0];
    let report = gate_release(&TrustParams::default(), &input);

    assert!(report.drift_previous.over_ceiling.is_empty());
    assert!(report.drift_previous.pre_clip_over_ceiling.is_empty());
    assert_eq!(
        report.drift_previous.hue_over_ceiling[0].probe,
        ProbeId::new("p50")
    );
    assert!(!report.drift_previous.pass);
    assert!(violations_contain(&report, |violation| matches!(
        violation,
        Violation::HueOverCeiling {
            reference: GateReference::Previous,
            ..
        }
    )));
}

#[test]
fn a_small_hue_rotation_within_the_ceiling_passes() {
    let mut input = baseline();
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[50].pre_clip = [50.0, 40.0, 0.0];
    }
    // 2° at chroma 40: `ΔH_ab ≈ 1.40`.
    input.candidate.probes[50].pre_clip = [50.0, 39.975_633_080_764_31, 1.395_979_869_701_459];
    let report = gate_release(&TrustParams::default(), &input);

    assert!(report.drift_previous.hue_over_ceiling.is_empty());
    assert!(report.passed, "{:?}", report.violations);
}

#[test]
fn a_probe_supported_only_in_the_reference_is_gated() {
    let mut input = baseline();
    input.candidate.probes[60] = with_sigma(&input.candidate.probes[60], 2.0);
    input.candidate.probes[60].post_clip = [52.5, 0.0, 0.0];
    let report = gate_release(&TrustParams::default(), &input);

    assert_eq!(
        report.drift_previous.over_ceiling[0].probe,
        ProbeId::new("p60")
    );
    assert!(!report.drift_previous.pass);
}

#[test]
fn a_probe_unsupported_in_both_versions_is_outside_the_bounded_set() {
    let mut input = baseline();
    input.candidate.probes[70] = with_sigma(&input.candidate.probes[70], 2.0);
    for version in [&mut input.previous, &mut input.anchor] {
        version.probes[70] = with_sigma(&version.probes[70], 2.0);
    }
    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.drift_previous.gated, 99);
    assert!(report.drift_previous.over_bound.is_empty());
    assert!(report.drift_previous.over_ceiling.is_empty());
    assert!(report.supported_regressions.is_empty());
    assert!(report.coverage_changes.is_empty());
}

#[test]
fn no_root_observations_means_no_root_gate() {
    let mut input = baseline();
    input.root_observations.clear();
    let report = gate_release(&TrustParams::default(), &input);
    assert_eq!(report.root_previous.probes, 0);
    assert!(report.root_previous.pass);
    assert!(report.root_anchor.pass);
}

#[test]
fn an_empty_candidate_fails_closed() {
    let mut input = baseline();
    input.candidate.probes.clear();
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!report.passed);
    assert!(report.violations.iter().any(|violation| matches!(
        violation,
        Violation::MissingProbe {
            role: looklab_trust::VersionRole::Candidate,
            ..
        }
    )));
    assert!(!report.drift_previous.pass);
}

#[test]
fn a_duplicate_probe_fails_closed() {
    let mut input = baseline();
    let duplicate = input.candidate.probes[0].clone();
    input.candidate.probes.push(duplicate);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!report.passed);
    assert!(report.violations.iter().any(|violation| matches!(
        violation,
        Violation::DuplicateProbe {
            role: looklab_trust::VersionRole::Candidate,
            ..
        }
    )));
}

#[test]
fn a_missing_reference_probe_fails_closed() {
    let mut input = baseline();
    input.previous.probes.remove(99);
    let report = gate_release(&TrustParams::default(), &input);

    assert!(!report.passed);
    assert!(report.violations.iter().any(|violation| matches!(
        violation,
        Violation::MissingProbe {
            role: looklab_trust::VersionRole::Previous,
            probe,
        } if probe == &ProbeId::new("p99")
    )));
}

#[test]
fn exposure_gauge_conversion_rescales_the_input() {
    let evaluate = |xyz: [f64; 3]| [xyz[0] * 2.0, xyz[1] * 3.0, xyz[2] * 4.0];
    let converted = convert_exposure_gauge(evaluate, 1.0);
    let output = converted([1.0, 2.0, 4.0]);
    assert!((output[0] - 4.0).abs() < 1e-12);
    assert!((output[1] - 12.0).abs() < 1e-12);
    assert!((output[2] - 32.0).abs() < 1e-12);
}

#[test]
fn gauge_exclusion_only_touches_the_clamped_ends() {
    assert!(exposure_gauge_excluded(5.5, 1.0));
    assert!(!exposure_gauge_excluded(5.5, 0.5));
    assert!(exposure_gauge_excluded(-11.5, -1.0));
    assert!(!exposure_gauge_excluded(0.0, 3.0));
}

mod bound {
    use super::*;
    use looklab_model::{Look, OutputPin, Tone, basis::TONE_COEFS};
    use looklab_trust::{
        BoundRootCase, BoundRootComparisons, ROOT_CONTEXT_METHOD, RootCasePrediction,
        RootComparisonStatus, RootContextReport, RootGateReport, RootMissingAdmission,
        gate_reanchor_bound, gate_release_bound,
    };

    fn family(c0: f64) -> Look {
        let mut look = Look::colorimetric();
        look.tone = Tone::spline(c0, [7.0; TONE_COEFS]).unwrap();
        look
    }

    fn rendered(prediction: &RootCasePrediction) -> [f64; 3] {
        match prediction {
            RootCasePrediction::Rendered(jab) => *jab,
            RootCasePrediction::Unavailable(_) => panic!("fixture requires a prediction"),
        }
    }

    // Same compact known-truth shoulder control used for the architecture study.
    fn inventory(family_shift: bool, realization_specific: bool) -> BoundRootComparisons {
        let truth = family(1.0);
        let previous = family(1.25);
        let anchor = family(0.75);
        let candidate = family(if family_shift { 3.5 } else { 1.25 });
        let mut cases = Vec::new();
        for (body, pin, exposure) in [
            ("A", OutputPin::parse("srgb@0.005").unwrap(), 1.0),
            ("B", OutputPin::parse("srgb@0.1").unwrap(), 1.125),
        ] {
            for i in 0..20 {
                let level = 0.36 + 0.036 * i as f64;
                let mut rgb = pin
                    .space()
                    .xyz_to_rgb_linear(looklab_model::solve::reference_white());
                rgb.r = level;
                rgb.g = level * (0.92 + 0.004 * i as f64);
                rgb.b = level * 0.90;
                let xyz = pin.space().rgb_linear_to_xyz(rgb);
                let render = |look: &Look, correction: f64| {
                    pin.try_render(look.eval(xyz.scale(exposure * correction)))
                        .unwrap()
                        .to_array()
                };
                let correction = |value| if realization_specific { value } else { 1.0 };
                cases.push(BoundRootCase {
                    case_id: format!("{body}:{i}"),
                    admission_ids: vec![body.to_owned()],
                    probe: ProbeId::new(format!("p{i}")),
                    weight: 0.5,
                    observed: render(&truth, 1.0),
                    candidate: RootCasePrediction::Rendered(render(
                        &candidate,
                        correction(if family_shift { 0.85 } else { 1.0 }),
                    )),
                    previous: RootCasePrediction::Rendered(render(&previous, correction(1.125))),
                    anchor: RootCasePrediction::Rendered(render(&anchor, correction(1.0625))),
                });
            }
        }
        BoundRootComparisons {
            inventory_revision: 4,
            inventory_digest: "private-inventory".to_owned(),
            required_admission_ids: vec!["A".to_owned(), "B".to_owned()],
            cases,
            missing: Vec::new(),
            previous_required: true,
            anchor_required: true,
        }
    }

    fn input() -> GateInput {
        let mut input = baseline();
        input.root_observations.clear();
        input
    }

    fn context(report: &RootGateReport) -> &RootContextReport {
        report.context.as_ref().unwrap()
    }

    fn status(report: &RootGateReport) -> RootComparisonStatus {
        context(report).status
    }

    fn compare(roots: &BoundRootComparisons) -> looklab_trust::GateReport {
        gate_release_bound(&TrustParams::default(), &input(), roots)
    }

    #[test]
    fn bound_single_context_matches_existing_root_gate_exactly() {
        let mut roots = inventory(true, false);
        roots.required_admission_ids.retain(|id| id == "A");
        roots.cases.retain(|case| case.admission_ids[0] == "A");
        let versions = |prediction: fn(&BoundRootCase) -> &RootCasePrediction| VersionProbes {
            probes: roots
                .cases
                .iter()
                .enumerate()
                .map(|(i, case)| probe(i, rendered(prediction(case)), 0.2))
                .collect(),
        };
        let mut input = GateInput {
            candidate: versions(|case| &case.candidate),
            previous: versions(|case| &case.previous),
            anchor: versions(|case| &case.anchor),
            root_observations: roots
                .cases
                .iter()
                .map(|case| RootObservation {
                    id: case.probe.clone(),
                    jab: case.observed,
                })
                .collect(),
            gated_since_anchor: Default::default(),
        };
        let params = TrustParams::default();
        let legacy = gate_release(&params, &input);
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(serialized["root_previous"].get("context").is_none());
        assert_eq!(
            serde_json::from_value::<looklab_trust::GateReport>(serialized).unwrap(),
            legacy
        );
        input.root_observations.clear();
        let mut bound = gate_release_bound(&params, &input, &roots);
        assert_eq!(status(&bound.root_previous), RootComparisonStatus::Fail);
        assert_eq!(context(&bound.root_previous).method, ROOT_CONTEXT_METHOD);
        bound.root_previous.context = None;
        bound.root_anchor.context = None;
        assert_eq!(bound, legacy);
    }

    #[test]
    fn bound_root_detects_camera_compensation_of_family_change() {
        let unchanged = compare(&inventory(false, false));
        assert!(unchanged.passed, "{:?}", unchanged.violations);
        assert_eq!(
            unchanged.root_previous.median,
            unchanged.root_previous.median_reference
        );
        assert_eq!(
            unchanged.root_previous.p95,
            unchanged.root_previous.p95_reference
        );
        let corrected = compare(&inventory(false, true));
        assert!(corrected.root_previous.median < corrected.root_previous.median_reference - 0.9);
        let shifted = compare(&inventory(true, false));
        assert_eq!(status(&shifted.root_previous), RootComparisonStatus::Fail);
        assert_eq!(status(&shifted.root_anchor), RootComparisonStatus::Fail);
        assert!(!shifted.passed);
        assert!((shifted.root_previous.median - 1.8252441630476277).abs() < 1e-10);
        assert!((shifted.root_previous.p95 - 2.4916376736382695).abs() < 1e-10);
        assert_eq!(shifted.root_previous.median_allowance, 0.3);
        assert_eq!(shifted.root_previous.p95_allowance, 0.5);
        assert_eq!(shifted.root_anchor.median_allowance, 0.5);
        assert_eq!(shifted.root_anchor.p95_allowance, 0.8);
        // Each shipped version uses its own correction; this is not a family-only
        // comparison and is deliberately shown as the discriminating control.
        let compensated = compare(&inventory(true, true));
        assert!(compensated.root_previous.pass);
        assert!(compensated.root_anchor.pass);
    }

    #[test]
    fn bound_root_weights_apply_to_errors_before_probe_quantiles() {
        let mut roots = inventory(false, false);
        roots.cases.retain(|case| case.probe == ProbeId::new("p0"));
        let a = &mut roots.cases[0];
        a.weight = 1.0;
        a.observed = [10.0, 0.0, 0.0];
        a.candidate = RootCasePrediction::Rendered([14.0, 0.0, 0.0]);
        a.previous = RootCasePrediction::Rendered(a.observed);
        a.anchor = a.previous.clone();
        let b = &mut roots.cases[1];
        b.weight = 3.0;
        b.observed = [20.0, 0.0, 0.0];
        b.candidate = RootCasePrediction::Rendered([18.0, 0.0, 0.0]);
        b.previous = RootCasePrediction::Rendered(b.observed);
        b.anchor = b.previous.clone();
        let report = compare(&roots);
        assert_eq!(report.root_previous.probes, 1);
        assert_eq!(report.root_previous.median, 2.5);
        assert_eq!(report.root_previous.p95, 2.5);
        assert_eq!(report.root_previous.median_reference, 0.0);
        assert_eq!(context(&report.root_previous).cases, 2);
    }

    #[test]
    fn bound_root_duplicate_case_does_not_change_votes() {
        let mut roots = inventory(true, false);
        let original = compare(&roots);
        roots.cases.extend_from_within(..9);
        roots.cases.reverse();
        assert_eq!(compare(&roots), original);
        let mut alias = roots.cases[0].clone();
        alias.admission_ids = vec!["alias".to_owned()];
        roots.required_admission_ids.push("alias".to_owned());
        roots.cases.push(alias.clone());
        let merged = compare(&roots);
        assert_eq!(
            merged.root_previous.median.to_bits(),
            original.root_previous.median.to_bits()
        );
        assert_eq!(
            merged.root_previous.p95.to_bits(),
            original.root_previous.p95.to_bits()
        );
        assert_eq!(context(&merged.root_previous).cases, 40);
        assert_eq!(context(&merged.root_previous).required_roots, 3);
        alias.weight *= 2.0;
        roots.cases.push(alias);
        assert_eq!(
            status(&compare(&roots).root_previous),
            RootComparisonStatus::Insufficient
        );
    }

    #[test]
    fn bound_root_missing_case_uses_common_subset_but_never_passes() {
        let mut roots = inventory(false, false);
        roots.cases[39].candidate = RootCasePrediction::Unavailable("private-context".to_owned());
        let report = compare(&roots);
        for root in [&report.root_previous, &report.root_anchor] {
            assert!(!root.pass);
            assert_eq!(status(root), RootComparisonStatus::Insufficient);
            assert_eq!(context(root).cases, 40);
            assert_eq!(context(root).comparable_cases, 39);
            assert_eq!(context(root).complete_probes, 19);
            assert_eq!(root.probes, 19);
        }
        assert_eq!(
            report.root_previous.median,
            report.root_previous.median_reference
        );
        assert!(!report.passed);
        assert!(
            report
                .violations
                .contains(&Violation::RootContextInsufficient {
                    reference: GateReference::Previous,
                })
        );
        let public = serde_json::to_string(&report).unwrap();
        assert!(!public.contains("private-context"));
        assert!(!public.contains("private-inventory"));
        roots.cases.pop();
        roots.missing.push(RootMissingAdmission {
            admission_id: "B".to_owned(),
            reason: "private-admission".to_owned(),
        });
        assert_eq!(
            status(&compare(&roots).root_previous),
            RootComparisonStatus::Insufficient
        );
    }

    #[test]
    fn bound_root_no_roots_and_no_reference_are_distinct_from_insufficient() {
        let mut roots = inventory(false, false);
        roots.cases.clear();
        roots.required_admission_ids.clear();
        let empty = compare(&roots);
        assert!(empty.passed);
        assert_eq!(
            status(&empty.root_previous),
            RootComparisonStatus::NoAdmittedRoots
        );
        roots.required_admission_ids.push("missing".to_owned());
        assert_eq!(
            status(&compare(&roots).root_previous),
            RootComparisonStatus::Insufficient
        );

        let mut roots = inventory(false, false);
        for case in &mut roots.cases {
            case.previous = RootCasePrediction::Unavailable("missing historic pin".to_owned());
            case.anchor = case.previous.clone();
        }
        let missing = compare(&roots);
        assert!(!missing.passed);
        assert_eq!(
            status(&missing.root_previous),
            RootComparisonStatus::Insufficient
        );
        roots.previous_required = false;
        roots.anchor_required = false;
        let mut first = input();
        first.previous = VersionProbes::default();
        first.anchor = VersionProbes::default();
        let report = gate_release_bound(&TrustParams::default(), &first, &roots);
        assert!(report.passed, "{:?}", report.violations);
        assert_eq!(
            status(&report.root_previous),
            RootComparisonStatus::NoReference
        );
        assert_eq!(
            status(&report.root_anchor),
            RootComparisonStatus::NoReference
        );
        assert_eq!(context(&report.root_previous).complete_probes, 20);
        roots.cases[0].candidate = RootCasePrediction::Unavailable("missing context".to_owned());
        let report = gate_release_bound(&TrustParams::default(), &first, &roots);
        assert!(!report.passed);
        assert_eq!(
            status(&report.root_previous),
            RootComparisonStatus::Insufficient
        );
    }

    #[test]
    fn bound_reanchor_only_requires_previous_root_operands() {
        let mut roots = inventory(false, false);
        for case in &mut roots.cases {
            case.anchor = RootCasePrediction::Unavailable("ignored old anchor".to_owned());
        }
        assert!(!compare(&roots).passed);
        let report = gate_reanchor_bound(&TrustParams::default(), &input(), &roots);
        assert_eq!(report.kind, GateKind::ReAnchor);
        assert!(report.passed, "{:?}", report.violations);
        assert_eq!(status(&report.root_previous), RootComparisonStatus::Pass);
        assert_eq!(
            status(&report.root_anchor),
            RootComparisonStatus::NoReference
        );
        roots.cases[0].previous = RootCasePrediction::Unavailable("previous required".to_owned());
        assert!(!gate_reanchor_bound(&TrustParams::default(), &input(), &roots).passed);
    }

    #[test]
    fn bound_root_rejects_invalid_data_and_never_falls_back_to_legacy() {
        let roots = inventory(false, false);
        let legacy = gate_release_bound(&TrustParams::default(), &baseline(), &roots);
        assert!(!legacy.passed);
        assert_eq!(
            status(&legacy.root_previous),
            RootComparisonStatus::Insufficient
        );
        for weight in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut invalid = roots.clone();
            invalid.cases[0].weight = weight;
            assert_eq!(
                status(&compare(&invalid).root_previous),
                RootComparisonStatus::Insufficient
            );
        }
        let mut invalid = roots;
        invalid.cases[0].observed[0] = f64::NAN;
        assert_eq!(
            status(&compare(&invalid).root_previous),
            RootComparisonStatus::Insufficient
        );
    }
}
