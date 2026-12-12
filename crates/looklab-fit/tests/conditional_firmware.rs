// SPDX-License-Identifier: AGPL-3.0-or-later
//! Actual native sample-model controls at immutable family and calibration pins.
#![cfg(feature = "synth")]

use looklab_fit::hierarchical::{
    BodyPin, BodyResume, BodyWarmStart, FamilyData, FirmwareArm, FirmwareEstimateStatus,
    FirmwareId, HierInput, HierOptions, LocalFirmwareReport, LocalFirmwareScope, PrecisionStatus,
    RealizationFit, fit_realizations,
};
use looklab_fit::synth::{MultiBodyConfig, multi_body};
use looklab_fit::{ContributorId, ExposureOffset, FitOptions, HoldoutGroupId, ImageIntent};
use looklab_schema::{NotEstimatedReason, NotResolvedReason, TrainingIdentification};

const T_SHIFT: f64 = 1.5;
const G_SHIFT: f64 = 0.075;

fn fixture(shift: [f64; 2], confounded: bool) -> (HierInput, HierOptions) {
    fixture_n(shift, confounded, 6)
}

fn fixture_n(shift: [f64; 2], confounded: bool, captures: usize) -> (HierInput, HierOptions) {
    // Each image is an independently generated scene/capture with known firmware,
    // independent point noise and fresh RAW samples from the same scene distribution.
    // In the matched controls, all captures have the same EV and RAW WB starts.
    let noise = 0.25_f64;
    let data = multi_body(&MultiBodyConfig {
        seed: 0x51e2_0033,
        bodies: 1,
        images_per_body: captures,
        samples_per_image: 300,
        look_families: 1,
        firmware: 2,
        firmware_shift: shift,
        exposure_modes: if confounded { 2 } else { 1 },
        wb_modes: 1,
        exposure_sd: 0.0,
        wb_sd: 0.0,
        hint_sd: 0.0,
        noise_ucs: noise,
        ..MultiBodyConfig::default()
    });
    let mut input = data.body_data();
    let body = &mut input.bodies[0];
    let realization = &mut body.realizations[0];
    input.families = vec![FamilyData::pinned(
        realization.target.clone(),
        data.truths[0].1.clone(),
    )];
    for (index, tag) in realization.images.iter_mut().enumerate() {
        tag.image.holdout_group = Some(HoldoutGroupId::new([index as u8 + 1; 32]));
        tag.image.capture_id = Some(looklab_fit::CaptureId::Image([index as u8 + 1; 16]));
    }
    let local = LocalFirmwareScope {
        realization: realization.id.clone(),
        target: realization.target.clone(),
    };
    let truth = &data.bodies[0];
    let options = HierOptions {
        local_firmware: [local].into_iter().collect(),
        body_pin: BodyPin::Published(vec![BodyResume {
            id: body.id.clone(),
            state: BodyWarmStart {
                delta: truth.truth_delta,
                exposure: truth
                    .truth_exposure
                    .iter()
                    .map(|&(mode, offset)| ExposureOffset { mode, offset })
                    .collect(),
                wb: truth.truth_wb.clone(),
            },
        }]),
        pinned_sigma: [(ContributorId(0), libm::log(noise))].into_iter().collect(),
        firmware_prior_sd: [1.5, 0.08],
        body_iterations: 6,
        fit: FitOptions {
            seed: 11,
            max_samples_per_image: 300,
            hessian_samples: 1800,
            max_sweeps: 16,
            sweep_budget: 1_000_000.0,
            exposure_prior_sd: 0.04,
            capture_wb_prior_sd: looklab_fit::CaptureWbPriorSd(0.008),
            run_gcv: false,
            ..FitOptions::default()
        },
        ..HierOptions::default()
    };
    (input, options)
}

fn solve(input: &HierInput, options: &HierOptions) -> RealizationFit {
    let fit = fit_realizations(input, options).expect("conditional native fit");
    assert_eq!(fit.local_firmware.len(), 1);
    assert_eq!(
        fit.local_firmware[0].scope,
        *options.local_firmware.iter().next().unwrap()
    );
    let target = &input.families[0];
    let looklab_fit::hierarchical::FamilyMode::Pinned(look) = &target.mode else {
        panic!("fixture must use an immutable family")
    };
    assert_eq!(fit.families[0].look.coef_vector(), look.coef_vector());
    assert!(fit.state.families.is_empty());
    let BodyPin::Published(pins) = &options.body_pin else {
        unreachable!()
    };
    let state = &pins[0].state;
    let body = &fit.bodies[0];
    assert_eq!(body.transform.delta().params(), state.delta.params());
    for pin in &state.exposure {
        let found = body
            .exposure
            .iter()
            .find(|row| row.mode == pin.mode)
            .map_or(0.0, |row| row.offset);
        assert_eq!(found, pin.offset);
    }
    for &(mode, expected) in &state.wb {
        let found = body
            .wb
            .iter()
            .find(|(key, _)| *key == mode)
            .map_or([0.0; 2], |(_, value)| *value);
        assert_eq!(found, expected);
    }
    fit
}

fn recovered(fit: &RealizationFit) -> [f64; 2] {
    let report = &fit.local_firmware[0];
    let reference = report.reference.as_ref().expect("firmware reference");
    assert_eq!(reference.version.as_str(), "1.0");
    let anchor = report
        .entries
        .iter()
        .find(|entry| &entry.firmware == reference)
        .unwrap();
    assert_eq!(anchor.status, FirmwareEstimateStatus::StructuralReference);
    assert_eq!(anchor.offset, Some([0.0; 2]));
    assert!(anchor.rank.is_none());
    let other = report
        .entries
        .iter()
        .find(|entry| entry.firmware.version.as_str() == "1.1")
        .unwrap();
    assert_eq!(
        other.status,
        FirmwareEstimateStatus::ConditionalPredictiveOffset,
        "{other:?}; {:?}",
        fit.diagnostics
    );
    assert!(other.matched_training_units.iter().all(|&units| units >= 2));
    let rank = other
        .rank
        .as_ref()
        .expect("data-only rank beyond free capture nuisance coordinates");
    assert_eq!(rank.rank, 2);
    assert!(rank.nuisance_rank > 0 && rank.residual_singular_values[1] > rank.tau);
    assert_eq!(other.precision, PrecisionStatus::NotAssessed);
    // Training-only rank/covariance does not establish independent prediction.
    assert!(
        other
            .heldout
            .as_ref()
            .is_none_or(|heldout| heldout.contrast.is_none() && heldout.reserve_counts == [0, 0])
    );
    other.offset.expect("certified conditional offset")
}

#[test]
fn tone_only_and_gain_only_recover_the_rendered_direction() {
    let (tone, options) = fixture([T_SHIFT, 0.0], false);
    let t = recovered(&solve(&tone, &options));
    let (gain, options) = fixture([0.0, G_SHIFT], false);
    let g = recovered(&solve(&gain, &options));
    assert!(t[0] > 0.25 * T_SHIFT, "tone-only estimate {t:?}");
    assert!(g[1] > 0.25 * G_SHIFT, "gain-only estimate {g:?}");
    assert!(
        t[0].abs() > g[0].abs() && g[1].abs() > t[1].abs(),
        "tone {t:?}; gain {g:?}"
    );
}

#[test]
fn free_noise_is_in_the_joint_conditional_estimator_covariance() {
    let (input, mut options) = fixture([T_SHIFT, G_SHIFT], false);
    options.pinned_sigma.clear();
    options.fit.max_sweeps = 30;
    let fit = solve(&input, &options);
    recovered(&fit);
    let covariance = fit.local_firmware[0]
        .covariance
        .as_ref()
        .expect("interior joint covariance");
    assert_eq!(covariance.clusters, 6);
    assert!(covariance.coordinates.iter().any(|coordinate| matches!(
        coordinate,
        looklab_fit::FirmwareCovarianceCoordinate::LogNoise(ContributorId(0))
    )));
    let n = covariance.coordinates.len();
    assert_eq!(covariance.sampling.len(), n * n);
    assert_eq!(covariance.prior.len(), n * n);
    assert!(covariance.sampling.iter().any(|&value| value > 0.0));
    for i in 0..n {
        assert!(covariance.sampling[i * n + i] >= 0.0 && covariance.prior[i * n + i] > 0.0);
        for j in 0..n {
            assert_eq!(
                covariance.sampling[i * n + j],
                covariance.sampling[j * n + i]
            );
            assert_eq!(covariance.prior[i * n + j], covariance.prior[j * n + i]);
        }
    }
}

#[test]
fn zero_truth_remains_small_and_stored_reference_survives_count_reversal() {
    let (mut input, mut options) = fixture([0.0, 0.0], false);
    let fit = solve(&input, &options);
    let zero = recovered(&fit);
    assert!(
        zero[0].abs() < 0.5 * T_SHIFT && zero[1].abs() < 0.5 * G_SHIFT,
        "zero truth {zero:?}"
    );
    let reference = fit.local_firmware[0].reference.clone().unwrap();
    let realization = &mut input.bodies[0].realizations[0];
    // Initially 3:3; keep two independent reference captures against three other captures.
    let index = realization
        .images
        .iter()
        .position(|tag| tag.firmware == reference)
        .unwrap();
    realization.images.remove(index);
    options
        .firmware_references
        .insert(realization.id.clone(), reference.clone());
    let reversed = solve(&input, &options);
    assert_eq!(
        reversed.local_firmware[0].reference.as_ref(),
        Some(&reference)
    );
    let zero_reversed = recovered(&reversed);
    assert!(
        zero_reversed[0].abs() < 0.5 * T_SHIFT && zero_reversed[1].abs() < 0.5 * G_SHIFT,
        "reversed zero truth {zero_reversed:?}"
    );
}

fn arm(report: &LocalFirmwareReport, firmware: &FirmwareId) -> Option<FirmwareArm> {
    report
        .arms()
        .expect("a publishable table")
        .into_iter()
        .find(|(id, _)| id == firmware)
        .map(|(_, arm)| arm)
}

fn not_resolved(arm: Option<FirmwareArm>) -> Option<NotResolvedReason> {
    match arm {
        Some(FirmwareArm::Estimated { evidence, .. }) => match evidence.training_identification {
            TrainingIdentification::NotResolved { reason } => Some(reason),
            TrainingIdentification::Resolved => None,
        },
        _ => None,
    }
}

#[test]
fn disjoint_modes_estimate_without_resolving_and_recipe_only_firmware_has_no_value() {
    let (mut input, options) = fixture([T_SHIFT, G_SHIFT], true);
    // Firmware and exposure mode are perfectly confounded. The RAW samples are
    // real synthetic renders, but there is no common exact native mode stratum.
    let realization = &mut input.bodies[0].realizations[0];
    let mut recipe = realization.images.pop().unwrap();
    recipe.image.intent = ImageIntent::Recipe;
    let recipe_firmware =
        FirmwareId::new(realization.id.body.clone(), realization.id.epoch, "1.9").unwrap();
    recipe.firmware = recipe_firmware.clone();
    realization.images.push(recipe);
    let unseen = FirmwareId::new(realization.id.body.clone(), realization.id.epoch, "1.8").unwrap();
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    let other = report
        .entries
        .iter()
        .find(|entry| entry.firmware.version.as_str() == "1.1")
        .unwrap();
    assert_eq!(
        other.status,
        FirmwareEstimateStatus::MatchedSupportBelowRule,
        "{other:?}; {:?}",
        fit.diagnostics
    );
    assert_eq!(other.matched_training_units, [0, 0]);
    assert!(other.offset.is_some() && other.rank.is_none());
    assert!(other.retained_native_rows > 0);
    assert_eq!(
        not_resolved(arm(report, &other.firmware)),
        Some(NotResolvedReason::NoMatchedSupport)
    );
    assert_eq!(
        arm(report, &recipe_firmware),
        Some(FirmwareArm::NotEstimated(NotEstimatedReason::NoFreeArm))
    );
    assert_eq!(arm(report, &unseen), None);
}

#[test]
fn a_one_unit_arm_enters_with_a_regularized_offset_and_is_not_resolved() {
    let (input, options) = fixture_n([T_SHIFT, G_SHIFT], false, 3);
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    let thin = report
        .entries
        .iter()
        .find(|entry| entry.firmware.version.as_str() == "1.1")
        .unwrap();
    assert_eq!(
        thin.status,
        FirmwareEstimateStatus::MatchedSupportBelowRule,
        "{thin:?}; {:?}",
        fit.diagnostics
    );
    // Matched captures share EV and RAW WB, so both reference units and the one thin unit
    // fall inside common support.
    assert_eq!(thin.matched_training_units, [2, 1]);
    let offset = thin.offset.expect("a regularized offset");
    assert!(
        offset[0] > 0.25 * T_SHIFT && offset[1] > 0.25 * G_SHIFT,
        "{offset:?}"
    );
    assert_eq!(
        not_resolved(arm(report, &thin.firmware)),
        Some(NotResolvedReason::SingleUnit)
    );
}

/// Every 1.1 capture shares its holdout unit (contributor, body and month) with a 1.0 capture.
/// The unit votes in neither arm, so the 1.1 arm has a free offset, rows and no independent
/// unit, and the shared batch is the reason it does not resolve.
#[test]
fn an_arm_sharing_its_unit_with_the_reference_enters_and_reads_shared_unit() {
    let (mut input, options) = fixture([T_SHIFT, G_SHIFT], false);
    for (index, tag) in input.bodies[0].realizations[0]
        .images
        .iter_mut()
        .enumerate()
    {
        if index == 0 || tag.firmware.version.as_str() == "1.1" {
            tag.image.holdout_group = Some(HoldoutGroupId::new([99; 32]));
        }
    }
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    let shared = report
        .entries
        .iter()
        .find(|entry| entry.firmware.version.as_str() == "1.1")
        .unwrap();
    assert_eq!(
        (shared.eligible_training_units, shared.shared_training_units),
        (0, 1),
        "{shared:?}"
    );
    assert!(shared.offset.is_some() && shared.retained_native_rows > 0);
    let arm = arm(report, &shared.firmware);
    assert_eq!(
        not_resolved(arm.clone()),
        Some(NotResolvedReason::SharedUnit)
    );
    let Some(FirmwareArm::Estimated { evidence, .. }) = arm else {
        unreachable!()
    };
    assert_eq!(evidence.native_units, 0);
}

/// A one-unit arm absorbs a mismatch common to every capture as firmware: it predicts that
/// version's photos better, but the attribution is wrong, which is why its difference is never
/// reported as resolved.
#[test]
fn a_one_unit_arm_absorbs_a_common_body_mismatch_without_resolving_it() {
    let (input, mut options) = fixture_n([0.0, 0.0], false, 3);
    let BodyPin::Published(pins) = &mut options.body_pin else {
        unreachable!()
    };
    // A 5% camera-space chroma overstatement, white preserved: `Δ += ε·(I − J/3)`.
    let e = 0.05;
    let extra = [
        2.0 * e / 3.0,
        -e / 3.0,
        -e / 3.0,
        2.0 * e / 3.0,
        -e / 3.0,
        -e / 3.0,
    ];
    let params = pins[0].state.delta.params();
    pins[0].state.delta =
        looklab_body::Delta6::new(core::array::from_fn(|i| params[i] + extra[i])).unwrap();
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    let thin = report
        .entries
        .iter()
        .find(|entry| entry.firmware.version.as_str() == "1.1")
        .unwrap();
    let offset = thin.offset.expect("a regularized offset");
    assert!(
        offset[1] < -0.02,
        "the arm absorbs the chroma mismatch: {offset:?}"
    );
    assert_eq!(
        not_resolved(arm(report, &thin.firmware)),
        Some(NotResolvedReason::SingleUnit)
    );
}

#[test]
fn independently_reserved_arms_compare_a_refitted_zero_contrast() {
    let (mut input, mut options) = fixture_n([T_SHIFT, G_SHIFT], false, 10);
    let realization = &mut input.bodies[0].realizations[0];
    let reserved = realization.images.split_off(6);
    let units = reserved
        .iter()
        .filter_map(|tag| tag.image.holdout_group)
        .collect();
    options.reserved_holdouts = vec![looklab_fit::hierarchical::ReservedRealization {
        realization: realization.id.clone(),
        units,
        images: reserved,
    }];
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    let other = report
        .entries
        .iter()
        .find(|row| row.firmware.version.as_str() == "1.1")
        .unwrap();
    assert_eq!(
        other.status,
        FirmwareEstimateStatus::ConditionalPredictiveOffset,
        "{other:?}; {:?}",
        fit.diagnostics
    );
    let mut heldout = other
        .heldout
        .as_ref()
        .expect("reserved differential diagnostic")
        .clone();
    assert_eq!(heldout.reserve_counts, [2, 2], "{heldout:?}");
    let contrast = heldout
        .contrast
        .as_ref()
        .expect("certified independently trained comparator");
    let error = |v: [f64; 3]| v.iter().map(|x| x * x).sum::<f64>();
    assert!(
        error(contrast.contrasted_error) < error(contrast.baseline_error),
        "{contrast:?}"
    );
    assert_eq!(other.precision, PrecisionStatus::NotAssessed);
    assert_eq!(
        heldout.upstream_independence,
        looklab_fit::UpstreamIndependence::Unverified
    );
    assert_eq!(heldout.evaluated_units.each_ref().map(Vec::len), [2, 2]);
    heldout.mark_upstream_overlap(&[HoldoutGroupId::new([255; 32])].into_iter().collect());
    assert_eq!(
        heldout.upstream_independence,
        looklab_fit::UpstreamIndependence::Unverified
    );
    heldout.mark_upstream_overlap(&[heldout.evaluated_units[0][0]].into_iter().collect());
    assert_eq!(
        heldout.upstream_independence,
        looklab_fit::UpstreamIndependence::KnownOverlap
    );
}

#[test]
fn recipe_stage_never_reestimates_native_firmware_offsets() {
    let (mut input, mut options) = fixture([T_SHIFT, G_SHIFT], false);
    options.fit.max_sweeps = 30;
    let native = solve(&input, &options);
    let realization = &mut input.bodies[0].realizations[0];
    let mut recipe = realization
        .images
        .iter()
        .find(|tag| tag.firmware.version.as_str() == "1.1")
        .unwrap()
        .clone();
    recipe.image.intent = ImageIntent::Recipe;
    recipe.image.capture_id = Some(looklab_fit::CaptureId::Image([200; 16]));
    recipe.image.holdout_group = Some(HoldoutGroupId::new([200; 32]));
    realization.images.push(recipe);
    let both = solve(&input, &options);
    assert!(
        both.native_publishable() && both.recipe_publishable(),
        "{:?}",
        both.diagnostics
    );
    assert_eq!(native.state.firmware, both.state.firmware);
    let effective = |fit: &RealizationFit| {
        fit.local_firmware[0]
            .entries
            .iter()
            .map(|entry| (entry.firmware.clone(), entry.offset))
            .collect::<Vec<_>>()
    };
    assert_eq!(effective(&native), effective(&both));
}

/// A recorded reference whose rows are all reserved stays the structural zero: no alternative
/// reference is created, and the other version is estimated against it with no matched support.
#[test]
fn a_held_reference_without_training_rows_keeps_its_identity_and_publishes() {
    let (mut input, mut options) = fixture([0.0; 2], false);
    let realization = &mut input.bodies[0].realizations[0];
    let old = realization.images[0].firmware.clone();
    let reserved: Vec<_> = realization
        .images
        .iter()
        .filter(|tag| tag.firmware == old)
        .cloned()
        .collect();
    options.reserved_holdouts = vec![looklab_fit::hierarchical::ReservedRealization {
        realization: realization.id.clone(),
        units: reserved
            .iter()
            .filter_map(|tag| tag.image.holdout_group)
            .collect(),
        images: reserved,
    }];
    realization.images.retain(|tag| tag.firmware != old);
    let other = realization.images[0].firmware.clone();
    options
        .firmware_references
        .insert(realization.id.clone(), old.clone());
    let eligibility = looklab_fit::eligible_local_firmware(&input, &options).unwrap();
    assert_eq!(eligibility.reference.as_ref(), Some(&old));
    assert!(eligibility.firmware.contains(&old) && eligibility.firmware.contains(&other));
    let fit = solve(&input, &options);
    let report = &fit.local_firmware[0];
    assert_eq!(report.reference.as_ref(), Some(&old));
    assert_eq!(arm(report, &old), Some(FirmwareArm::Reference));
    assert_eq!(
        not_resolved(arm(report, &other)),
        Some(NotResolvedReason::NoMatchedSupport),
        "{:?}",
        report.entries
    );
}
