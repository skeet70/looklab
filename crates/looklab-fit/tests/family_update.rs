// SPDX-License-Identifier: AGPL-3.0-or-later
#![cfg(feature = "synth")]

use std::collections::BTreeMap;

use looklab_body::{Cov6, Delta6};
use looklab_color::ucs::{UcsSpace, ucs_to_jmh};
use looklab_fit::synth::{MultiBodyConfig, multi_body};
use looklab_fit::{
    BodyParameters, CalibrationPin, CaptureId, CaptureNuisance, ComponentGauge, ContributorId,
    ExposureModeId, ExposureOffset, FamilyMode, FamilyNativeEndpoint, FamilyNativeFit, FitOptions,
    HierImage, HierInput, HierOptions, ImageIntent, Look, NativeAttempt, RealizationData,
    WbModeClass, firmware_look, fit_calibration_release, fit_experimental_body_calibration,
    fit_family_recipe, fit_family_update,
};
use looklab_model::clip::soft_clip;
use looklab_model::realization::{
    ControlResponseModel, ControlValue, ExposureInput, LayerKind, realize,
};
use looklab_model::solve::reference_model;
use looklab_samples::{SampleFlags, SampleSet};
use looklab_schema::{ControlKey, SimKey};

const CLIP: f64 = 0.058;
const FIRMWARE: f64 = 0.26;
const D: f64 = 0.75;
const RECIPE_MODE: ExposureModeId = ExposureModeId(91);

fn shadow_tone() -> ControlKey {
    ControlKey::new("shadow_tone").expect("control")
}

/// Puts a realization's control-response model under its own body, epoch and native sim, as the
/// worker pairs them; firmware support reads setting defaults only from a matching model.
fn own_model(realization: &mut RealizationData) {
    if let Some(model) = &mut realization.model {
        model.body = realization.id.body.clone();
        model.epoch = realization.id.epoch.get();
        model.base_sim = realization.id.native_sim.clone();
    }
}

fn options() -> HierOptions {
    HierOptions {
        fit: FitOptions {
            max_samples_per_image: 40,
            hessian_samples: 128,
            max_sweeps: 44,
            recipe_sweeps: 8,
            sweep_budget: 300_000.0,
            n_eff: 140.0,
            fit_residual: false,
            exposure_prior_sd: 0.035,
            capture_wb_prior_sd: looklab_fit::CaptureWbPriorSd(0.006),
            body_wb_prior_sd: looklab_fit::BodyWbPriorSd(0.006),
            exposure_mode_prior_sd: 0.4,
            ..FitOptions::default()
        },
        outer_iterations: 1,
        body_iterations: 8,
        ..HierOptions::default()
    }
}

fn render(tag: &mut HierImage, look: &Look, delta: Delta6, xi: f64, wb: [f64; 2]) {
    let image = &mut tag.image;
    let transform = image.transform.mul(&delta.transform());
    let exposure = libm::exp2(xi);
    let gain = [
        libm::exp(wb[0]) * exposure,
        exposure,
        libm::exp(wb[1]) * exposure,
    ];
    let samples = &image.samples;
    let out: Vec<_> = samples
        .in_rgb()
        .iter()
        .map(|rgb| {
            let xyz = transform.mul_vec(core::array::from_fn(|i| f64::from(rgb[i]) * gain[i]));
            let clean = look.eval(looklab_fit::Xyz::from_array(xyz));
            let xyz = reference_model().jmh_to_xyz(ucs_to_jmh(clean, UcsSpace::Ucs));
            let linear = looklab_fit::RgbSpace::Srgb.xyz_to_rgb_linear(xyz);
            linear.to_array().map(|value| soft_clip(value, CLIP) as f32)
        })
        .collect();
    image.samples = SampleSet::new(
        samples.header().clone(),
        samples.in_rgb().to_vec(),
        out,
        samples.density_w().to_vec(),
        vec![SampleFlags::NONE; samples.n()],
    )
    .expect("synthetic rendering is valid")
    .into();
    image.exposure_hint = 0.0;
}

fn pin_fixture() -> (HierInput, CalibrationPin, ControlResponseModel) {
    pin_fixture_with_images(4)
}

fn pin_fixture_with_images(
    images_per_body: usize,
) -> (HierInput, CalibrationPin, ControlResponseModel) {
    let mut input = multi_body(&MultiBodyConfig {
        seed: 0x5ca1_3c2a,
        bodies: 3,
        images_per_body,
        samples_per_image: 40,
        look_families: 1,
        firmware: 2,
        exposure_modes: 1,
        wb_modes: 1,
        ..MultiBodyConfig::default()
    })
    .body_data();
    let schema = looklab_schema::validate_control_schema(include_str!(
        "../../../data/bodies/fujifilm-x-t5.yaml"
    ))
    .expect("valid schema");
    let sim = SimKey::new("classic_chrome").expect("sim");
    let control = shadow_tone();
    let response = ControlResponseModel::zeroed(&schema, 1, &sim, 1).expect("CRM template");
    let mut truth = response.clone();
    truth
        .controls
        .iter_mut()
        .find(|entry| entry.key == control)
        .expect("tone control")
        .values
        .iter_mut()
        .find(|entry| entry.value == ControlValue::Step(3))
        .expect("tone setting")
        .delta
        .add(LayerKind::Tone, 0, D);
    let base = Look::colorimetric_spline()
        .expect("identity spline")
        .with_owned_neutral_axis();
    let reference = input.bodies.remove(0);
    let gauge = ComponentGauge {
        designated: reference.transform.body().clone(),
        exposure_mode: reference.default_mode,
        wb_mode: reference.default_wb_mode,
        anchored_delta: false,
    };
    let mut bodies = vec![BodyParameters {
        id: reference.id,
        transform: reference.transform.with_delta(Delta6::ZERO, Cov6::ZERO),
        exposure: vec![ExposureOffset {
            mode: gauge.exposure_mode,
            offset: -0.0,
        }],
        wb: vec![(gauge.wb_mode, [-0.0, 0.0])],
    }];
    for (body_index, body) in input.bodies.iter_mut().enumerate() {
        let delta = Delta6::new([0.008, -0.004, 0.002, 0.0, -0.003, -0.0]).expect("finite delta");
        let xi = 0.03 * (body_index as f64 + 1.0);
        let wb = [0.002, -0.003];
        bodies.push(BodyParameters {
            id: body.id.clone(),
            transform: body.transform.with_delta(delta, Cov6::ZERO),
            exposure: vec![ExposureOffset {
                mode: body.default_mode,
                offset: xi,
            }],
            wb: vec![(body.default_wb_mode, wb)],
        });
        let realization = &mut body.realizations[0];
        realization.id.native_sim = sim.clone();
        realization.model = Some(response.clone());
        own_model(realization);
        let raw = [
            realization.images[0].image.samples.clone(),
            realization.images[1].image.samples.clone(),
        ];
        for (index, tag) in realization.images.iter_mut().enumerate() {
            if index >= 2 {
                if index < 4 {
                    tag.image.samples = raw[index % 2].clone();
                }
                tag.image
                    .settings
                    .set(control.clone(), ControlValue::Step(3));
            }
            let realized = realize(
                &base,
                Some(&truth),
                &tag.image.settings,
                ExposureInput::CapturedRaw,
            )
            .expect("known realization");
            let look = firmware_look(
                &realized.look,
                [if index % 2 == 0 { 0.0 } else { FIRMWARE }, 0.0],
            );
            render(tag, &look, delta, xi, wb);
        }
        if body_index == 0 {
            let mut sibling = realization.clone();
            sibling.id.native_sim = SimKey::new("sibling").expect("sim");
            own_model(&mut sibling);
            sibling.images.truncate(2);
            body.realizations.push(sibling);
        }
    }
    (
        input,
        CalibrationPin {
            bodies,
            gauge,
            log_sigma: BTreeMap::from([(ContributorId(1), libm::log(0.13))]),
            joint_covariance: None,
        },
        truth,
    )
}

fn certified(attempt: NativeAttempt<FamilyNativeFit>) -> FamilyNativeFit {
    match attempt {
        NativeAttempt::Certified(fit) => fit,
        NativeAttempt::Unfinished(state, progress) => panic!(
            "native update did not certify after {} outer passes ({progress:?})",
            state.outer_iterations
        ),
        NativeAttempt::NotFitted(outcome) => panic!("unexpected not-fitted outcome: {outcome:?}"),
    }
}

#[cfg(feature = "long-tests")]
#[test]
fn reserved_member_support_and_conditional_transfer_are_separate() {
    use looklab_fit::HoldoutGroupId;
    use looklab_fit::hierarchical::{ReservedRealization, TransferCalibration};
    use looklab_fit::model_error::UnsupportedHoldout;

    let (mut input, pin, _) = pin_fixture_with_images(8);
    let mut options = options();
    for (body_index, body) in input.bodies.iter_mut().enumerate() {
        body.realizations.truncate(1);
        let realization = &mut body.realizations[0];
        let unit = HoldoutGroupId::new([body_index as u8 + 1; 32]);
        let mut images = realization.images.split_off(4);
        for tag in &mut images {
            tag.image.holdout_group = Some(unit);
        }
        options.reserved_holdouts.push(ReservedRealization {
            realization: realization.id.clone(),
            units: std::collections::BTreeSet::from([unit]),
            images,
        });
    }
    let native = certified(fit_family_update(&input, &options, &pin).unwrap());
    let family = &native.fit.families[0];
    let cohort = family.holdout_measurements.cohort.as_ref().unwrap();
    assert_eq!(cohort.bodies.len(), 2);
    assert!(
        cohort
            .bodies
            .iter()
            .all(|body| body.captures == 4 && body.supported_cells > 0)
    );
    assert!(cohort.field.evidence.iter().any(|&evidence| evidence));
    let transfer = family.holdout_measurements.transfer.as_ref().unwrap();
    assert_eq!(transfer.calibration, TransferCalibration::CohortPinned);
    assert!(transfer.discrepancy.bodies.iter().all(|body| {
        body.captures == 4
            && body.supported_cells > 0
            && body.unsupported != Some(UnsupportedHoldout::ConditionalRefitFailed)
    }));
    assert!(
        transfer
            .discrepancy
            .field
            .evidence
            .iter()
            .any(|&evidence| evidence)
    );
    let probe_set = looklab_model::probes::v1();
    assert!(
        family
            .probes
            .probes
            .iter()
            .zip(&probe_set.probes)
            .any(|(probe, definition)| {
                let input = looklab_model::LookInput::new(definition.xyz);
                let transfer = &transfer.discrepancy.field;
                cohort.field.evidence_at(&input, family.output_space)
                    && transfer.evidence_at(&input, family.output_space)
                    && probe.post_sigma_de * probe.post_sigma_de
                        < transfer.radial(&input, family.output_space)
            }),
        "transfer variance was included in every shared measured probe"
    );
}

fn response_effect(
    model: &ControlResponseModel,
    look: &Look,
    setting: &looklab_fit::Settings,
) -> f64 {
    let rendered =
        realize(look, Some(model), setting, ExposureInput::CapturedRaw).expect("realization");
    let probes = looklab_model::probes::v1();
    probes
        .probes
        .iter()
        .map(|probe| rendered.look.eval(probe.xyz).j - look.eval(probe.xyz).j)
        .sum::<f64>()
        / probes.probes.len() as f64
}

#[test]
fn family_update_owns_only_the_family_exposure_origin() {
    let (mut input, mut pin, _) = pin_fixture();
    pin.bodies[1].exposure[0].offset += 0.08;
    let raw = looklab_samples::RerenderGroupId::new([17; 16]);
    for realization in &mut input.bodies[0].realizations {
        let image = &mut realization.images[0].image;
        let samples = &image.samples;
        let mut header = samples.header().clone();
        header.rerender_group = Some(raw);
        image.samples = SampleSet::new(
            header,
            samples.in_rgb().to_vec(),
            samples.out_rgb().to_vec(),
            samples.density_w().to_vec(),
            samples.flags().to_vec(),
        )
        .unwrap()
        .into();
    }
    let native = certified(fit_family_update(&input, &options(), &pin).expect("family update"));
    let mut total = 0.0;
    let mut count = 0.0;
    let mut body_means = Vec::new();
    for body in &input.bodies {
        let mut body_total = 0.0;
        let mut body_count = 0.0;
        for realization in &body.realizations {
            let fit = native
                .fit
                .realizations
                .iter()
                .find(|fit| fit.id == realization.id)
                .unwrap();
            for (tag, nuisance) in realization.images.iter().zip(&fit.images) {
                let weight = if tag.image.samples.header().rerender_group == Some(raw) {
                    0.5
                } else {
                    1.0
                };
                body_total += weight * (nuisance.exposure - tag.image.exposure_hint);
                body_count += weight;
            }
        }
        total += body_total;
        count += body_count;
        body_means.push(body_total / body_count);
    }
    assert!((total / count).abs() < 1e-10, "family means {body_means:?}");
    assert!(
        body_means.iter().any(|mean| mean.abs() > 0.01),
        "pinned body means {body_means:?}"
    );
}

#[test]
fn family_update_binds_capture_pin_and_estimates_new_capture() {
    let (mut input, calibration, _) = pin_fixture();
    let pinned = CaptureNuisance {
        id: CaptureId::Rerender {
            credential: [1; 16],
            group: [2; 16],
        },
        exposure: 0.002,
        wb_log_r: 0.001,
        wb_log_b: -0.001,
        covariance: [[0.001, 0.0, 0.0], [0.0, 0.0001, 0.0], [0.0, 0.0, 0.0001]],
    };
    for realization in &mut input.bodies[0].realizations {
        realization.images[0].image.capture_id = Some(pinned.id);
    }
    let fresh = CaptureId::Image([3; 16]);
    input.bodies[0].realizations[0].images[1].image.capture_id = Some(fresh);
    let mut options = options();
    options.pinned_captures = vec![pinned];
    // Holding capture pins during the Look stage changes the joint starting point.
    options.outer_iterations = HierOptions::default().outer_iterations;
    let sd = looklab_model::file::ExposureOriginSd::checked(0.012).unwrap();
    options.pinned_origin_sd = Some(sd);
    let fit = certified(fit_family_update(&input, &options, &calibration).unwrap()).fit;
    assert_eq!(
        fit.captures.iter().find(|record| record.id == pinned.id),
        Some(&pinned)
    );
    let found = fit
        .captures
        .iter()
        .find(|record| record.id == fresh)
        .expect("fresh capture estimate");
    assert!(
        found.exposure.abs() < 0.035
            && found.wb_log_r.abs() < 0.006
            && found.wb_log_b.abs() < 0.006,
        "fresh capture estimate {found:?}"
    );
    assert!(
        found
            .covariance
            .iter()
            .enumerate()
            .all(|(i, row)| row[i] > 0.0)
    );
    assert_eq!(fit.families[0].probes.exposure_origin_sd, Some(sd));
    for realization in &input.bodies[0].realizations {
        let result = fit
            .realizations
            .iter()
            .find(|entry| entry.id == realization.id)
            .unwrap();
        let nuisance = &result.images[0];
        assert!((nuisance.exposure - pinned.exposure).abs() < 1e-12);
        assert!((nuisance.wb_log_r - pinned.wb_log_r).abs() < 1e-12);
        assert!((nuisance.wb_log_b - pinned.wb_log_b).abs() < 1e-12);
    }
}

#[test]
fn family_update_free_coordinates_and_recipe_locality() {
    let (mut input, pin, truth) = pin_fixture();
    let options = options();
    let native = certified(fit_family_update(&input, &options, &pin).expect("family update"));
    let family = &native.fit.families[0];
    let certificate = native
        .fit
        .diagnostics
        .family_certificate
        .expect("joint certificate");
    assert!(certificate.certificate.is_certified_stationary());
    let work = certificate.work.expect("certificate dimensions");
    let local: usize = native
        .fit
        .realizations
        .iter()
        .map(|realization| {
            1 + 3 * realization.images.len()
                + realization
                    .model
                    .as_ref()
                    .map_or(0, |model| model.parameter_ids().len())
        })
        .sum();
    let free_firmware = family
        .firmware
        .iter()
        .filter(|(key, _)| {
            let realization = native
                .fit
                .realizations
                .iter()
                .find(|realization| realization.id == key.realization)
                .expect("firmware's realization");
            realization.firmware_reference.as_ref() != Some(&key.firmware)
        })
        .count();
    assert_eq!(
        work.dim,
        family.look.layout().residual.start - looklab_model::basis::S_COEFS
            + work.residual_coordinates
            + 2 * free_firmware
            + local
    );
    assert_eq!(native.fit.components, vec![pin.gauge.clone()]);
    assert_eq!(
        native.native_log_sigma[&ContributorId(1)].to_bits(),
        pin.log_sigma[&ContributorId(1)].to_bits()
    );
    assert!(native.fit.estimated_noise.contains_key(&ContributorId(2)));
    assert!(!native.fit.estimated_noise.contains_key(&ContributorId(1)));
    assert!(native.native_log_sigma[&ContributorId(2)] < -0.5);
    for (expected, actual) in pin.bodies[1..].iter().zip(&native.fit.bodies) {
        assert_eq!(
            postcard::to_allocvec(expected).unwrap(),
            postcard::to_allocvec(actual).unwrap()
        );
    }
    for (index, body) in input.bodies.iter().enumerate() {
        let realization = &body.realizations[0];
        let fit = native
            .fit
            .realizations
            .iter()
            .find(|fit| fit.id == realization.id)
            .expect("native realization");
        let crm = fit.model.as_ref().expect("evidenced CRM");
        let setting = &realization.images[2].image.settings;
        let expected = response_effect(&truth, &family.look, setting);
        let effect = response_effect(crm, &family.look, setting);
        assert!(expected.abs() > 0.15, "synthetic response {expected}");
        assert!(
            (effect - expected).abs() < expected.abs() * 0.45,
            "body {index} response {effect} vs {expected}"
        );
        assert!(
            (fit.clip_k - CLIP).abs() < 0.018,
            "body {index} clip {}",
            fit.clip_k
        );
        let first = &realization.images[0].firmware;
        let second = &realization.images[1].firmware;
        let offset = |id| {
            family
                .firmware
                .iter()
                .find(|(candidate, _)| {
                    candidate.realization == realization.id && &candidate.firmware == id
                })
                .expect("firmware offset")
                .1[0]
        };
        let shift = offset(second) - offset(first);
        assert!(
            (shift - FIRMWARE).abs() < 0.09,
            "body {index} firmware {shift}"
        );
    }
    assert!(native.fit.realizations[1].model.is_none());

    let reconstructed = FamilyNativeEndpoint::from_bytes(&native.endpoint.to_bytes().unwrap())
        .expect("persisted endpoint");
    let calibrated_recipe_contributor = ContributorId(92);
    let mut recipe_pin = pin.clone();
    recipe_pin
        .log_sigma
        .insert(calibrated_recipe_contributor, 0.45);
    let control = shadow_tone();
    let recipe_tone = ControlValue::Step(0);
    let recipe_only = CaptureId::Rerender {
        credential: [6; 16],
        group: [7; 16],
    };
    for (index, realization) in input.bodies[0].realizations.iter_mut().enumerate() {
        let calibrated = &pin.bodies[1];
        let mut recipe = realization.images[0].clone();
        recipe.image.intent = ImageIntent::Recipe;
        recipe.image.contributor = calibrated_recipe_contributor;
        recipe.image.exposure_mode = RECIPE_MODE;
        recipe.wb_mode = WbModeClass(91);
        if index == 0 {
            recipe
                .image
                .settings
                .set(control.clone(), recipe_tone.clone());
        }
        let desired = if index == 0 { 0.22 } else { -0.18 };
        let offset = family
            .firmware
            .iter()
            .find(|(id, _)| id.realization == realization.id && id.firmware == recipe.firmware)
            .expect("firmware offset")
            .1;
        render(
            &mut recipe,
            &firmware_look(&family.look, offset),
            calibrated.transform.delta(),
            desired,
            [0.005, -0.004],
        );
        realization.images.push(recipe);
        {
            let mut calibrated_recipe = realization.images[0].clone();
            calibrated_recipe.image.intent = ImageIntent::Recipe;
            calibrated_recipe.image.capture_id = Some(recipe_only);
            let pinned_mode = calibrated
                .exposure
                .iter()
                .find(|entry| entry.mode == calibrated_recipe.image.exposure_mode)
                .unwrap();
            render(
                &mut calibrated_recipe,
                &firmware_look(&family.look, offset),
                calibrated.transform.delta(),
                pinned_mode.offset + if index == 0 { 0.3 } else { -0.3 },
                calibrated.wb[0].1,
            );
            realization.images.push(calibrated_recipe);
        }
    }
    let mut recipe_options = options.clone();
    recipe_options.fit.sweep_budget *= 0.99;
    recipe_options.fit.recipe_sweeps = 0;
    let recipe = fit_family_recipe(&input, &recipe_options, &recipe_pin, &reconstructed)
        .expect("standalone recipe fit with a changed budget and calibrated recipe-only sigma");
    let offset = |index: usize| {
        recipe.realizations[index]
            .local_modes
            .as_ref()
            .unwrap_or_else(|| {
                panic!(
                    "recipe {index}: {:?} {:?}",
                    recipe.realizations[index].hold, recipe.realizations[index].certificate
                )
            })
            .exposure
            .iter()
            .find(|entry| entry.mode == RECIPE_MODE)
            .expect("local exposure")
            .offset
    };
    assert!((offset(0) - 0.22).abs() < 0.04);
    assert!((offset(1) + 0.18).abs() < 0.04);
    for result in &recipe.realizations[..2] {
        let native = native
            .fit
            .realizations
            .iter()
            .find(|native| native.id == result.parameters.id)
            .unwrap();
        let published = &result.parameters.images[..native.images.len()];
        let native_mean = native
            .images
            .iter()
            .map(|image| image.exposure)
            .sum::<f64>();
        let published_mean = published.iter().map(|image| image.exposure).sum::<f64>();
        assert!(
            (published_mean - native_mean).abs() < 1e-10,
            "native exposure mean changed"
        );
    }
    assert!(
        recipe.realizations[0]
            .parameters
            .images
            .last()
            .unwrap()
            .exposure
            > 0.1,
        "recipe exposure in calibrated mode should be free"
    );
    let exposure = |index: usize| {
        recipe.realizations[index]
            .parameters
            .captures
            .iter()
            .find(|capture| capture.id == recipe_only)
            .expect("realization-local capture")
            .exposure
    };
    assert!(exposure(0) > 0.1 && exposure(1) < -0.1);
    let tone_was_observed = |model: &ControlResponseModel| {
        model
            .support
            .observed(&control)
            .is_some_and(|support| support.observed.contains(&recipe_tone))
    };
    assert!(!tone_was_observed(
        native.fit.realizations[0]
            .model
            .as_ref()
            .expect("native CRM")
    ));
    assert!(tone_was_observed(
        recipe.realizations[0]
            .parameters
            .model
            .as_ref()
            .expect("recipe CRM")
    ));
    let recipe_model = recipe.realizations[0].parameters.model.as_ref().unwrap();
    assert_eq!(
        recipe_model
            .support
            .observed(&control)
            .unwrap()
            .evidence
            .iter()
            .find(|e| e.value == recipe_tone)
            .unwrap()
            .kind,
        looklab_model::realization::EvidenceKind::RecipeOnly
    );
    assert!(recipe.realizations[1].parameters.model.is_none());
    assert!(
        !native.fit.bodies[0]
            .exposure
            .iter()
            .any(|entry| entry.mode == RECIPE_MODE)
    );

    let mut wrong_pin = pin.clone();
    wrong_pin.bodies[1].exposure[0].offset += 0.02;
    assert!(matches!(
        fit_family_recipe(&input, &options, &wrong_pin, &reconstructed),
        Err(looklab_fit::FitError::NativeStageMismatch)
    ));
    let mut wrong_sigma = recipe_pin;
    let native_contributor = input.bodies[0].realizations[0].images[0].image.contributor;
    let previous_sigma = wrong_sigma
        .log_sigma
        .get(&native_contributor)
        .copied()
        .unwrap_or(0.0);
    wrong_sigma
        .log_sigma
        .insert(native_contributor, previous_sigma + 0.1);
    assert!(matches!(
        fit_family_recipe(&input, &options, &wrong_sigma, &reconstructed),
        Err(looklab_fit::FitError::NativeStageMismatch)
    ));
    let mut missing_mode = pin.clone();
    missing_mode.bodies[1].exposure.clear();
    assert!(matches!(
        fit_family_update(&input, &options, &missing_mode),
        Err(looklab_fit::FitError::CalibrationPin {
            cause: looklab_fit::CalibrationPinError::ExposureMode(_),
            ..
        })
    ));

    for recipe in input.bodies[0].realizations[0]
        .images
        .iter_mut()
        .filter(|tag| tag.image.intent == ImageIntent::Recipe)
    {
        recipe.image.transform = looklab_fit::Mat3::diag([0.0; 3]);
    }
    let fallback =
        fit_family_recipe(&input, &options, &pin, &reconstructed).expect("native fallback");
    let held = &fallback.realizations[0];
    assert_eq!(held.hold, Some(looklab_fit::RecipeHold::Infeasible));
    assert!(!held.parameters.recipe_fitted);
    assert_eq!(
        held.parameters.clip_k.to_bits(),
        native.fit.realizations[0].clip_k.to_bits()
    );
    assert_eq!(held.parameters.model, native.fit.realizations[0].model);
}

#[test]
fn cold_gcv_ignores_recipe_rows_and_propagates_calibration_covariance() {
    let (mut input, pin, _) = pin_fixture();
    input.bodies.truncate(1);
    input.bodies[0].realizations.truncate(1);
    input.bodies[0].realizations[0].images.truncate(1);
    let mut options = options();
    options.fit.max_samples_per_image = 16;
    options.fit.hessian_samples = 32;
    options.fit.n_eff = 80.0;
    options.fit.clip_prior = (CLIP, 0.003);
    let native = certified(fit_family_update(&input, &options, &pin).expect("cold family update"));
    assert!(native.fit.diagnostics.sample_exclusions.is_empty());
    let family = &native.fit.families[0];
    let realization = &mut input.bodies[0].realizations[0];
    let mut recipe = realization.images[0].clone();
    recipe.image.intent = ImageIntent::Recipe;
    recipe.image.exposure_mode = RECIPE_MODE;
    recipe.wb_mode = WbModeClass(91);
    render(
        &mut recipe,
        &family.look,
        pin.bodies[1].transform.delta(),
        0.25,
        [0.01, 0.0],
    );
    let mut recipe_only = realization.clone();
    recipe_only.id.native_sim = SimKey::new("recipe-only").expect("sim");
    own_model(&mut recipe_only);
    recipe_only.images = vec![recipe];
    input.bodies[0].realizations.push(recipe_only);
    let mut uncertain = pin.clone();
    let transform = &mut uncertain.bodies[1].transform;
    *transform = transform.with_delta(transform.delta(), Cov6::isotropic(0.008));
    let repeated = certified(
        fit_family_update(&input, &options, &uncertain).expect("repeat cold family update"),
    );
    assert!(repeated.fit.diagnostics.sample_exclusions.is_empty());
    let repeated_family = &repeated.fit.families[0];
    assert_eq!(family.lambdas, repeated_family.lambdas);
    assert_eq!(
        family
            .look
            .coef_vector()
            .into_iter()
            .map(f64::to_bits)
            .collect::<Vec<_>>(),
        repeated_family
            .look
            .coef_vector()
            .into_iter()
            .map(f64::to_bits)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        native.fit.diagnostics.family_certificate,
        repeated.fit.diagnostics.family_certificate
    );
    assert!(
        family
            .probes
            .probes
            .iter()
            .zip(&repeated_family.probes.probes)
            .any(|(without, with)| with.post_sigma_de > without.post_sigma_de + 1e-5)
    );

    let camera = &pin.bodies[1];
    let offset = family.firmware[0].1;
    let before = firmware_look(&family.look, offset);
    render(
        &mut input.bodies[0].realizations[0].images[0],
        &firmware_look(&before, [0.8, 0.0]),
        camera.transform.delta(),
        camera.exposure[0].offset,
        camera.wb[0].1,
    );
    let changed = certified(fit_family_update(&input, &options, &pin).expect("changed native fit"));
    let changed_family = &changed.fit.families[0];
    let after = firmware_look(&changed_family.look, changed_family.firmware[0].1);
    let probes = looklab_model::probes::v1();
    let average_shift = probes
        .probes
        .iter()
        .map(|probe| (before.eval(probe.xyz).j - after.eval(probe.xyz).j).abs())
        .sum::<f64>()
        / probes.probes.len() as f64;
    assert!(
        average_shift > 0.1,
        "free target response shifted by {average_shift}"
    );
    assert_eq!(
        postcard::to_allocvec(&native.fit.bodies).unwrap(),
        postcard::to_allocvec(&changed.fit.bodies).unwrap()
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn family_update_propagates_joint_calibration_coordinates() {
    use looklab_fit::{
        CalibrationCoordinate, CalibrationJointCovariance, CaptureAxis, DeltaAxis, WbAxis,
    };
    use looklab_model::file::CalibrationCovarianceState;

    let (mut input, mut pin, _) = pin_fixture();
    let mut options = options();
    options.fit.run_gcv = false;
    options.fit.clip_prior = (CLIP, 0.003);
    options.fit.max_samples_per_image = 16;
    options.fit.hessian_samples = 32;
    let captures = [CaptureId::Image([1; 16]), CaptureId::Image([2; 16])];
    for (body, id) in input.bodies.iter_mut().zip(captures) {
        body.realizations.truncate(1);
        body.realizations[0].images[0].image.capture_id = Some(id);
        for tag in &body.realizations[0].images {
            pin.log_sigma.insert(tag.image.contributor, libm::log(0.13));
        }
        options.pinned_captures.push(CaptureNuisance {
            id,
            exposure: 0.0,
            wb_log_r: 0.0,
            wb_log_b: 0.0,
            covariance: [[0.0; 3]; 3],
        });
    }
    let delta_sd = 0.001;
    for body in &mut pin.bodies {
        body.transform = body
            .transform
            .with_delta(body.transform.delta(), Cov6::isotropic(delta_sd));
    }
    let baseline = certified(fit_family_update(&input, &options, &pin).unwrap());
    assert!(baseline.fit.families[0].probes.probes.iter().all(
        |probe| probe.calibration_covariance == CalibrationCovarianceState::PartialDelta
            && !probe.supported
    ));

    let mut coordinates = Vec::new();
    let mut direction = Vec::new();
    for body in &pin.bodies {
        for axis in [
            DeltaAxis::D0,
            DeltaAxis::D1,
            DeltaAxis::D2,
            DeltaAxis::D3,
            DeltaAxis::D4,
            DeltaAxis::D5,
        ] {
            coordinates.push(CalibrationCoordinate::Delta(body.id.clone(), axis));
            direction.push(0.0);
        }
        if body.id.as_str() != pin.gauge.designated.as_str() {
            coordinates.push(CalibrationCoordinate::ModeExposure(
                body.id.clone(),
                body.exposure[0].mode,
            ));
            direction.push(if body.id == pin.bodies[1].id {
                0.015
            } else {
                0.0
            });
            for axis in [WbAxis::Red, WbAxis::Blue] {
                coordinates.push(CalibrationCoordinate::ModeWhiteBalance(
                    body.id.clone(),
                    body.wb[0].0,
                    axis,
                ));
                direction.push(if body.id == pin.bodies[2].id && axis == WbAxis::Red {
                    0.004
                } else {
                    0.0
                });
            }
        }
    }
    for (i, id) in captures.into_iter().enumerate() {
        for axis in [
            CaptureAxis::Exposure,
            CaptureAxis::WhiteBalance(WbAxis::Red),
            CaptureAxis::WhiteBalance(WbAxis::Blue),
        ] {
            coordinates.push(CalibrationCoordinate::Capture(id, axis));
            direction.push(match axis {
                CaptureAxis::Exposure => {
                    if i == 0 {
                        0.008
                    } else {
                        -0.008
                    }
                }
                CaptureAxis::WhiteBalance(WbAxis::Blue) if i == 0 => 0.003,
                _ => 0.0,
            });
        }
    }
    let mut lower = Vec::new();
    for (row, coordinate) in coordinates.iter().enumerate() {
        for (column, &change) in direction[..=row].iter().enumerate() {
            let delta_variance =
                if row == column && matches!(coordinate, CalibrationCoordinate::Delta(..)) {
                    delta_sd * delta_sd
                } else {
                    0.0
                };
            lower.push(delta_variance + direction[row] * change);
        }
    }
    pin.joint_covariance =
        Some(CalibrationJointCovariance::new(coordinates.clone(), lower).unwrap());
    let uncertain = certified(fit_family_update(&input, &options, &pin).unwrap());
    let before = &baseline.fit.families[0].probes.probes;
    let after = &uncertain.fit.families[0].probes.probes;
    assert!(
        after
            .iter()
            .all(|probe| probe.calibration_covariance == CalibrationCovarianceState::Complete)
    );
    assert!(
        before
            .iter()
            .zip(after)
            .any(|(a, b)| b.sigma_de > a.sigma_de + 1e-4)
    );

    for (coordinate, change) in coordinates.into_iter().zip(direction) {
        match coordinate {
            CalibrationCoordinate::ModeExposure(id, mode) => {
                let body = pin.bodies.iter_mut().find(|body| body.id == id).unwrap();
                body.exposure
                    .iter_mut()
                    .find(|entry| entry.mode == mode)
                    .unwrap()
                    .offset += change;
            }
            CalibrationCoordinate::ModeWhiteBalance(id, class, axis) => {
                let body = pin.bodies.iter_mut().find(|body| body.id == id).unwrap();
                body.wb.iter_mut().find(|entry| entry.0 == class).unwrap().1[axis as usize] +=
                    change;
            }
            CalibrationCoordinate::Capture(id, axis) => {
                let capture = options
                    .pinned_captures
                    .iter_mut()
                    .find(|capture| capture.id == id)
                    .unwrap();
                match axis {
                    CaptureAxis::Exposure => capture.exposure += change,
                    CaptureAxis::WhiteBalance(WbAxis::Red) => capture.wb_log_r += change,
                    CaptureAxis::WhiteBalance(WbAxis::Blue) => capture.wb_log_b += change,
                }
            }
            CalibrationCoordinate::Delta(..) => {}
        }
    }
    let shifted = certified(fit_family_update(&input, &options, &pin).unwrap());
    let shifted = &shifted.fit.families[0].probes.probes;
    let (predicted, measured) = before
        .iter()
        .zip(after)
        .zip(shifted)
        .filter(|((a, b), c)| a.pre_clip_reliable && b.pre_clip_reliable && c.pre_clip_reliable)
        .map(|((a, b), c)| {
            let predicted = (b.sigma_de * b.sigma_de - a.sigma_de * a.sigma_de)
                .max(0.0)
                .sqrt();
            let measured = b
                .ucs
                .to_array()
                .into_iter()
                .zip(c.ucs.to_array())
                .map(|(before, after)| (before - after) * (before - after))
                .sum::<f64>()
                .sqrt();
            (predicted, measured)
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("finite reliable probe");
    assert!(
        measured > 0.02,
        "perturbation moved probes by only {measured}"
    );
    assert!(
        (predicted - measured).abs() <= (0.1 * measured).max(0.02),
        "joint calibration predicted {predicted}, refit moved {measured}"
    );
}

#[cfg(feature = "parallel")]
#[test]
fn concurrent_family_update_reproduces_serial_probe_covariance() {
    use looklab_fit::FitThreads;
    use std::num::NonZeroUsize;

    let mut input = multi_body(&MultiBodyConfig {
        seed: 0xea53_2452,
        bodies: 2,
        images_per_body: 2,
        samples_per_image: 16,
        look_families: 1,
        firmware: 1,
        exposure_modes: 1,
        wb_modes: 1,
        ..MultiBodyConfig::default()
    })
    .body_data();
    let look = Look::colorimetric();
    for body in &mut input.bodies {
        for tag in &mut body.realizations[0].images {
            render(tag, &look, Delta6::ZERO, 0.0, [0.0; 2]);
        }
    }
    let fit = |threads| {
        let mut options = options();
        options.threads = threads;
        options.fit.max_samples_per_image = 16;
        options.fit.hessian_samples = 32;
        options.fit.n_eff = 80.0;
        options.fit.clip_prior = (CLIP, 0.003);
        options.fit.run_gcv = false;
        let NativeAttempt::Certified(calibration) =
            fit_calibration_release(&input, &options).expect("calibration fit")
        else {
            panic!("calibration did not certify");
        };
        certified(fit_family_update(&input, &options, &calibration.pin).expect("family update"))
    };
    let serial = fit(FitThreads::SERIAL);
    let concurrent = fit(FitThreads::new(NonZeroUsize::new(3).unwrap()));
    let serial = &serial.fit.families[0];
    let concurrent = &concurrent.fit.families[0];
    assert_eq!(serial.probe_covariance_absence, None);
    assert_eq!(concurrent.probe_covariance_absence, None);
    assert!(!serial.probes.probes.is_empty());
    assert_eq!(
        postcard::to_allocvec(&serial.probes).unwrap(),
        postcard::to_allocvec(&concurrent.probes).unwrap()
    );
}

#[test]
fn experimental_calibration_separates_sensor_from_pinned_targets() {
    let dataset = multi_body(&MultiBodyConfig {
        seed: 0xea53_2451,
        bodies: 3,
        images_per_body: 4,
        samples_per_image: 40,
        look_families: 2,
        firmware: 1,
        exposure_modes: 1,
        wb_modes: 1,
        ..MultiBodyConfig::default()
    });
    let mut input = dataset.body_data();
    input.bodies = vec![input.bodies.remove(1)];
    let truth =
        Delta6::new([0.032, -0.023, 0.018, 0.009, -0.015, 0.025]).expect("valid sensor delta");
    for realization in &mut input.bodies[0].realizations {
        let look = dataset
            .truth(&realization.target.family)
            .expect("synthetic target");
        for tag in &mut realization.images {
            render(tag, look, truth, 0.0, [0.0; 2]);
        }
    }
    let mut options = options();
    options.fit.clip_prior = (CLIP, 0.003);
    let mut seed = input.clone();
    seed.families.truncate(1);
    seed.bodies[0]
        .realizations
        .retain(|realization| realization.target == seed.families[0].target);
    let shared = CaptureId::Rerender {
        credential: [4; 16],
        group: [5; 16],
    };
    seed.bodies[0].realizations[0].images[0].image.capture_id = Some(shared);
    let capture_count = seed.bodies[0].realizations[0].images.len();
    for (index, tag) in seed.bodies[0].realizations[0]
        .images
        .iter_mut()
        .enumerate()
        .skip(1)
    {
        tag.image.capture_id = Some(CaptureId::Image([index as u8; 16]));
    }
    let mut sibling = seed.bodies[0].realizations[0].clone();
    sibling.id.native_sim = SimKey::new("sibling").unwrap();
    own_model(&mut sibling);
    sibling.images.truncate(1);
    seed.bodies[0].realizations.push(sibling);
    for family in &mut input.families {
        family.mode = FamilyMode::Pinned(Box::new(
            dataset.truth(&family.target.family).unwrap().clone(),
        ));
    }
    let NativeAttempt::Certified(experimental) =
        fit_experimental_body_calibration(&input, &options).expect("experimental fit")
    else {
        panic!("experimental body did not certify");
    };
    let error = |fit: &looklab_fit::NativeCalibration| {
        fit.pin.bodies[0]
            .transform
            .delta()
            .params()
            .iter()
            .zip(truth.params())
            .map(|(found, expected)| (found - expected) * (found - expected))
            .sum::<f64>()
            .sqrt()
    };
    let pinned_error = error(&experimental);
    let NativeAttempt::Certified(singleton) =
        fit_calibration_release(&seed, &options).expect("singleton fit")
    else {
        panic!("singleton did not certify");
    };
    assert_eq!(singleton.captures.len(), capture_count);
    assert!(
        singleton
            .captures
            .iter()
            .any(|capture| capture.id == shared)
    );
    let covariance = singleton
        .pin
        .joint_covariance
        .as_ref()
        .expect("joint marginal");
    let exposure: Vec<_> = covariance
        .coordinates()
        .iter()
        .enumerate()
        .filter_map(|(index, coordinate)| {
            matches!(
                coordinate,
                looklab_fit::CalibrationCoordinate::Capture(_, looklab_fit::CaptureAxis::Exposure)
            )
            .then_some(index)
        })
        .collect();
    assert_eq!(exposure.len(), capture_count);
    for row in 0..covariance.coordinates().len() {
        let origin = exposure
            .iter()
            .map(|&column| covariance.at(row, column))
            .sum::<f64>();
        assert!(
            origin.abs() < 1e-7,
            "reference direction remains in marginal: {origin}"
        );
    }
    assert_eq!(singleton.origin_sets.len(), 1);
    assert_eq!(
        singleton.origin_sets[0].families,
        vec![seed.families[0].target.clone()]
    );
    let free_error = error(&singleton);
    assert!(
        pinned_error < 0.009 && pinned_error < free_error * 0.4,
        "pinned {pinned_error} vs singleton {free_error}"
    );
    assert!(
        experimental.pin.bodies[0]
            .transform
            .covariance()
            .standard_deviations()
            .iter()
            .all(|sd| *sd > 0.0)
    );
}
