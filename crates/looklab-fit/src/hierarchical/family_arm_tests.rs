// SPDX-License-Identifier: AGPL-3.0-or-later
//! The family path's firmware arms under the shared unit, matched-support and rank rules
//! (docs/02 §4.2), evaluated at a given endpoint without a fit.

use super::*;
use crate::synth::{MultiBodyConfig, MultiBodyDataset, multi_body};
use crate::{CaptureId, HoldoutGroupId};
use looklab_color::Xyz;
use looklab_samples::SampleSet;
use looklab_schema::{
    EvidenceConditioning, FirmwareEvidence, NotResolvedReason, TrainingIdentification,
};

const CLIP_K: f64 = 0.03;
const SHIFT: [f64; FIRMWARE_PARAMETERS] = [1.5, 0.075];

/// Six captures on one body, alternating firmware 1.0 and 1.1; with two exposure modes the
/// versions never share a mode.
fn config(exposure_modes: usize) -> MultiBodyConfig {
    MultiBodyConfig {
        seed: 0x51e2_0033,
        bodies: 1,
        images_per_body: 6,
        samples_per_image: 300,
        look_families: 1,
        firmware: 2,
        firmware_shift: SHIFT,
        exposure_modes,
        wb_modes: 1,
        exposure_sd: 0.0,
        wb_sd: 0.0,
        hint_sd: 0.0,
        noise_ucs: 0.25,
        ..MultiBodyConfig::default()
    }
}

fn dataset(exposure_modes: usize) -> MultiBodyDataset {
    multi_body(&config(exposure_modes))
}

/// The input with each capture in holdout unit `unit(image)`.
fn input(data: &MultiBodyDataset, unit: impl Fn(usize) -> u8) -> HierInput {
    let mut input = data.body_data();
    for (index, tag) in input.bodies[0].realizations[0]
        .images
        .iter_mut()
        .enumerate()
    {
        tag.image.holdout_group = Some(HoldoutGroupId::new([unit(index); 32]));
        tag.image.capture_id = Some(CaptureId::Image([index as u8 + 1; 16]));
    }
    input
}

/// Replaces every capture's rows by exactly achromatic inputs at 40 luminances, rendered through
/// the truth Look with the capture's firmware offset. With no input chroma a gain offset has no
/// effect, so only the tone offset is identified.
fn achromatic(data: &MultiBodyDataset, input: &mut HierInput) {
    let truth = &data.truths[0].1;
    for tag in &mut input.bodies[0].realizations[0].images {
        let offset = data
            .firmware_truth
            .iter()
            .find(|(id, _)| *id == tag.firmware)
            .map_or([0.0; FIRMWARE_PARAMETERS], |(_, offset)| *offset);
        let look = firmware_look(truth, offset);
        let inverse = tag
            .image
            .transform
            .inverse()
            .expect("camera matrix inverts");
        let mut in_rgb = Vec::new();
        let mut out_rgb = Vec::new();
        for step in 0..40 {
            let y = 0.02 * libm::pow(45.0, f64::from(step) / 39.0);
            let xyz = Xyz::new(0.950_455_927_051_671_6 * y, y, 1.089_057_750_759_878_4 * y);
            in_rgb.push(inverse.mul_vec(xyz.to_array()).map(|v| v as f32));
            let linear = RgbSpace::Srgb
                .xyz_to_rgb_linear(looklab_model::composition::ucs_to_xyz(look.eval(xyz)));
            out_rgb.push(
                [linear.r, linear.g, linear.b].map(|v| looklab_model::soft_clip(v, CLIP_K) as f32),
            );
        }
        let mut header = tag.image.samples.header().clone();
        header.n = in_rgb.len() as u32;
        let n = in_rgb.len();
        tag.image.samples = SampleSet::new(
            header,
            in_rgb,
            out_rgb,
            vec![1.0; n],
            vec![looklab_samples::SampleFlags::NONE; n],
        )
        .expect("achromatic rows")
        .into();
    }
}

/// The 1.1 arm's evidence at an endpoint of initial states, the truth Look and the true offset.
fn arm_evidence(data: &MultiBodyDataset, input: &HierInput, budget: f64) -> FirmwareEvidence {
    let options = HierOptions {
        fit: FitOptions {
            max_samples_per_image: 300,
            ..FitOptions::default()
        },
        firmware_prior_sd: [1.5, 0.08],
        ..HierOptions::default()
    };
    let state_indices = state_indices(&input.bodies);
    let groups = components(&input.bodies, &options.fit);
    let gauges: Vec<ComponentGauge> =
        gauge_bindings(&input.bodies, &groups, &[], &[], &options.fit)
            .expect("gauge bindings")
            .into_iter()
            .map(|binding| binding.gauge)
            .collect();
    let designated = designated_bodies(&input.bodies, &gauges);
    let realization_states: Vec<RealizationState> = input
        .bodies
        .iter()
        .flat_map(|body| {
            body.realizations
                .iter()
                .map(|realization| RealizationState::initial(realization, CLIP_K))
        })
        .collect();
    let contributors = contributors_of(&input.bodies);
    let sigma = initial_sigma(&contributors);
    let family = &input.families[0].target.family;
    let looks: BTreeMap<LookId, Look> = [(family.clone(), data.truths[0].1.clone())].into();
    let mut body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
    for (state, body) in body_states.iter_mut().zip(&input.bodies) {
        for realization in &body.realizations {
            let all: Vec<usize> = (0..realization.images.len()).collect();
            ensure_modes(state, &realization.images, &all);
        }
    }
    let realization = &input.bodies[0].realizations[0];
    let arm = data
        .firmware_truth
        .iter()
        .find(|(id, _)| id.version.as_str() == "1.1")
        .map(|(id, _)| realization.firmware_key(id))
        .expect("the 1.1 arm");
    let firmware: BTreeMap<FamilyFirmwareId, [f64; FIRMWARE_PARAMETERS]> =
        [(arm.clone(), SHIFT)].into();
    let pool = family_pool(
        family,
        None,
        &input.bodies,
        &state_indices,
        &body_states,
        &realization_states,
        false,
        true,
        None,
        &firmware,
        &options.fit,
    );
    let endpoint = conditional_firmware::FamilyEndpoint {
        certified: true,
        state_indices: &state_indices,
        body_states: &body_states,
        realization_states: &realization_states,
        looks: &looks,
        groups: &groups,
        gauges: &gauges,
        designated: &designated,
        sigma: &sigma,
        contributors: &contributors,
    };
    let mut remaining = budget;
    let arms = family_firmware_arms(
        family,
        &pool,
        &firmware,
        &input.bodies,
        &endpoint,
        &options,
        &mut remaining,
    )
    .expect("family arms");
    match arms.into_iter().find(|(key, _)| *key == arm) {
        Some((_, FirmwareArm::Estimated { evidence, .. })) => evidence,
        other => panic!("the 1.1 arm is estimated: {other:?}"),
    }
}

fn reason(evidence: &FirmwareEvidence) -> Option<NotResolvedReason> {
    match evidence.training_identification {
        TrainingIdentification::Resolved => None,
        TrainingIdentification::NotResolved { reason } => Some(reason),
    }
}

#[test]
fn a_matched_two_unit_arm_resolves_conditionally_on_the_endpoint() {
    let data = dataset(1);
    let evidence = arm_evidence(&data, &input(&data, |index| index as u8 + 1), f64::MAX);
    assert_eq!(reason(&evidence), None, "{evidence:?}");
    assert_eq!(evidence.native_units, 3);
    assert!(
        evidence
            .matched_units
            .is_some_and(|units| units.iter().all(|&count| count >= 2)),
        "{evidence:?}"
    );
    assert_eq!(evidence.rank, Some(2));
    assert_eq!(
        evidence.conditioned_on,
        Some(EvidenceConditioning::EndpointLookHeld)
    );
}

#[test]
fn versions_in_disjoint_exposure_modes_have_no_matched_support() {
    let data = dataset(2);
    let evidence = arm_evidence(&data, &input(&data, |index| index as u8 + 1), f64::MAX);
    assert_eq!(
        reason(&evidence),
        Some(NotResolvedReason::NoMatchedSupport),
        "{evidence:?}"
    );
    assert_eq!(evidence.native_units, 3);
    assert!(evidence.conditioned_on.is_some());
}

#[test]
fn an_arm_in_one_unit_reads_single_unit() {
    let data = dataset(1);
    let unit = |index: usize| if index % 2 == 1 { 9 } else { index as u8 + 1 };
    let evidence = arm_evidence(&data, &input(&data, unit), f64::MAX);
    assert_eq!(
        reason(&evidence),
        Some(NotResolvedReason::SingleUnit),
        "{evidence:?}"
    );
    assert_eq!(evidence.native_units, 1);
}

/// Every 1.1 capture shares its unit with a 1.0 capture: the unit votes in neither arm, the arm
/// still rests on rows, and the shared batch is the reason named before any other.
#[test]
fn an_arm_sharing_its_unit_with_the_reference_reads_shared_unit() {
    let data = dataset(1);
    let unit = |index: usize| {
        if index % 2 == 1 || index == 0 {
            9
        } else {
            index as u8 + 1
        }
    };
    let evidence = arm_evidence(&data, &input(&data, unit), f64::MAX);
    assert_eq!(
        reason(&evidence),
        Some(NotResolvedReason::SharedUnit),
        "{evidence:?}"
    );
    assert_eq!(evidence.native_units, 0);
    assert!(evidence.retained_rows > 0);
}

#[test]
fn achromatic_rows_cannot_separate_tone_from_gain() {
    let data = dataset(1);
    let mut input = input(&data, |index| index as u8 + 1);
    achromatic(&data, &mut input);
    let evidence = arm_evidence(&data, &input, f64::MAX);
    assert_eq!(
        reason(&evidence),
        Some(NotResolvedReason::RankDeficient),
        "{evidence:?}"
    );
    assert!(evidence.rank.is_some_and(|rank| rank < 2));
}

#[test]
fn an_arm_without_budget_for_the_comparison_reads_not_evaluated() {
    let data = dataset(1);
    let evidence = arm_evidence(&data, &input(&data, |index| index as u8 + 1), 0.0);
    assert_eq!(
        reason(&evidence),
        Some(NotResolvedReason::NotEvaluated),
        "{evidence:?}"
    );
    assert_eq!(evidence.matched_units, None);
    assert_eq!(evidence.rank, None);
    assert_eq!(evidence.conditioned_on, None);
}

/// The 1.1 arm of body 0 after fitting `input`.
#[cfg(feature = "long-tests")]
fn fitted_evidence(input: &HierInput) -> FirmwareEvidence {
    let options = HierOptions {
        fit: FitOptions {
            seed: 11,
            max_samples_per_image: 300,
            hessian_samples: 1800,
            max_sweeps: 16,
            sweep_budget: f64::MAX,
            run_gcv: false,
            ..FitOptions::default()
        },
        firmware_prior_sd: [1.5, 0.08],
        ..HierOptions::default()
    };
    let fit = fit_hierarchical(input, &options).expect("the family fit completes");
    let realization = &input.bodies[0].realizations[0].id;
    match fit
        .firmware_arms
        .iter()
        .find(|(key, _)| &key.realization == realization && key.firmware.version.as_str() == "1.1")
    {
        Some((_, FirmwareArm::Estimated { evidence, .. })) => *evidence,
        other => panic!(
            "body 0's 1.1 arm is estimated: {other:?}; {:?}",
            fit.diagnostics
        ),
    }
}

/// Holding the Look fixed could flatter an arm whose realization is the family's only evidence,
/// since the Look was fitted to those rows (docs/02 §4.2). The same captures as the whole family
/// read no more resolved, matched or ranked than beside a second body. About 18 minutes.
#[cfg(feature = "long-tests")]
#[test]
fn a_whole_family_member_is_no_more_resolved_than_beside_a_second_body() {
    let data = dataset(1);
    let alone = input(&data, |index| index as u8 + 1);
    let mut beside = alone.clone();
    let mut other = multi_body(&MultiBodyConfig {
        bodies: 2,
        ..config(1)
    })
    .body_data()
    .bodies
    .remove(1);
    for (index, tag) in other.realizations[0].images.iter_mut().enumerate() {
        tag.image.holdout_group = Some(HoldoutGroupId::new([index as u8 + 101; 32]));
        tag.image.capture_id = Some(CaptureId::Image([index as u8 + 101; 16]));
    }
    beside.bodies.push(other);

    let (alone, beside) = (fitted_evidence(&alone), fitted_evidence(&beside));
    assert!(alone.conditioned_on.is_some() && beside.conditioned_on.is_some());
    let resolved = |evidence: &FirmwareEvidence| reason(evidence).is_none();
    assert!(
        !resolved(&alone) || resolved(&beside),
        "alone {alone:?}, beside {beside:?}"
    );
    let (Some(alone_units), Some(beside_units)) = (alone.matched_units, beside.matched_units)
    else {
        panic!("matched support evaluated: alone {alone:?}, beside {beside:?}");
    };
    assert!(
        alone_units
            .iter()
            .zip(beside_units)
            .all(|(alone, beside)| *alone <= beside),
        "alone {alone:?}, beside {beside:?}"
    );
    assert!(
        alone.rank.unwrap_or(0) <= beside.rank.unwrap_or(0),
        "alone {alone:?}, beside {beside:?}"
    );
}
