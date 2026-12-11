// SPDX-License-Identifier: AGPL-3.0-or-later
//! Control-response ownership in the hierarchical native stage (docs/02 §4.2, §4.3).

use super::*;
use crate::synth::{ControlSynthConfig, ControlledDataset, SynthConfig, controlled_dataset_with};
use looklab_body::BodyPrior;
#[cfg(feature = "long-tests")]
use looklab_model::basis::ToneBasis;
use looklab_model::realization::{ControlValue, Settings};
#[cfg(feature = "long-tests")]
use looklab_model::realization::{LayerKind, TONE_ANCHORED};
use looklab_schema::{ControlKey, ControlSchema, SimKey, TargetVersion};

const SEED: u64 = 0x0c0f_7e57;
#[cfg(feature = "long-tests")]
const IMAGES: usize = 4;
#[cfg(feature = "long-tests")]
const SAMPLES: usize = 80;

fn schema() -> ControlSchema {
    looklab_schema::validate_control_schema(include_str!(
        "../../../../data/bodies/fujifilm-x-t5.yaml"
    ))
    .expect("schema")
}

fn sim() -> SimKey {
    SimKey::new("provia").expect("sim")
}

fn key(name: &str) -> ControlKey {
    ControlKey::new(name).expect("control key")
}

fn zero_model(schema: &ControlSchema) -> ControlResponseModel {
    ControlResponseModel::zeroed(schema, 1, &sim(), 1).expect("model")
}

fn value_of(model: &ControlResponseModel, control: &str, name: &str) -> ControlValue {
    let key = key(control);
    model
        .controls
        .iter()
        .find(|entry| entry.key == key)
        .and_then(|entry| {
            entry.values.iter().find(|value| match &value.value {
                ControlValue::Enum(value) => value.as_str() == name,
                ControlValue::Step(step) => step.to_string() == name,
                ControlValue::Bool(value) => value.to_string() == name,
            })
        })
        .map(|value| value.value.clone())
        .expect("declared value")
}

/// Every look-affecting control stated at its default, then `control = value`.
fn settings_at(model: &ControlResponseModel, control: &str, value: ControlValue) -> Settings {
    let mut settings = Settings::new();
    for entry in &model.controls {
        settings.set(entry.key.clone(), entry.default.clone());
    }
    for entry in &model.wb.controls {
        settings.set(entry.key.clone(), entry.default.clone());
    }
    settings.set(key(control), value);
    settings
}

fn options() -> HierOptions {
    HierOptions {
        fit: FitOptions {
            seed: SEED,
            run_gcv: false,
            fit_residual: false,
            hessian_samples: 800,
            sweep_budget: f64::MAX,
            ..FitOptions::default()
        },
        ..HierOptions::default()
    }
}

#[cfg(feature = "long-tests")]
fn dataset(
    schema: &ControlSchema,
    truth: ControlResponseModel,
    settings: Vec<Settings>,
) -> ControlledDataset {
    dataset_with_samples(schema, truth, settings, SAMPLES, None)
}

#[cfg(feature = "long-tests")]
fn dataset_with_samples(
    schema: &ControlSchema,
    truth: ControlResponseModel,
    settings: Vec<Settings>,
    samples_per_image: usize,
    group: Option<[u8; 16]>,
) -> ControlledDataset {
    let groups = vec![group; settings.len()];
    controlled_dataset_with(
        &ControlSynthConfig {
            base: SynthConfig {
                seed: SEED,
                samples_per_image,
                noise_ucs: 0.4,
                ..SynthConfig::default()
            },
            schema: schema.clone(),
            epoch: 1,
            base_sim: sim(),
            settings,
            groups,
            response_scale: 0.0,
            truth_seed: SEED,
        },
        truth,
    )
}

fn input(schema: &ControlSchema, data: &ControlledDataset) -> HierInput {
    let body = schema.body.clone();
    let firmware =
        FirmwareId::new(body.clone(), ControlEpochId::new(1), "1.0").expect("firmware identity");
    let images: Vec<HierImage> = data
        .images
        .iter()
        .map(|image| HierImage {
            image: image.clone(),
            firmware: firmware.clone(),
            wb_mode: WbModeClass(0),
        })
        .collect();
    let target = FamilyTargetId {
        family: LookId::new("provia").expect("family id"),
        version: TargetVersion::new(1).expect("target version"),
    };
    let prior = BodyPrior {
        source: A0Source::Dng,
        a0_a: images[0].image.transform,
        a0_d65: images[0].image.transform,
    };
    HierInput {
        families: vec![FamilyData {
            target: target.clone(),
            mode: FamilyMode::Fit,
            previous_support: None,
        }],
        bodies: vec![BodyData {
            id: body.clone(),
            transform: InputTransform::prior(
                looklab_body::BodyId::new(body.as_str()).expect("body id"),
                TransformVersion::new(1),
                prior,
            ),
            default_mode: ExposureModeId(0),
            default_wb_mode: WbModeClass(0),
            charts: Vec::new(),
            warm: None,
            realizations: vec![RealizationData {
                id: BodyRealizationId {
                    body,
                    epoch: ControlEpochId::new(1),
                    native_sim: sim(),
                },
                target,
                model: Some(zero_model(schema)),
                images,
                warm: None,
            }],
        }],
    }
}

/// At 32 replicates, stated/empirical sampling ratios on rendered probes were
/// 1.027 (highlight), 1.132 (shadow), and 0.949 (both). The coefficient-space
/// pooled ratio was 0.801.
#[test]
fn recipe_joint_covariance_tracks_rendered_capture_replication() {
    recipe_joint_covariance_replication(8);
}

#[test]
#[ignore = "32-replicate covariance diagnostic"]
fn recipe_joint_covariance_render_diagnostic() {
    recipe_joint_covariance_replication(32);
}

fn recipe_joint_covariance_replication(repetitions: u64) {
    let schema = schema();
    let truth = zero_model(&schema);
    let mut settings = Vec::new();
    for _ in 0..3 {
        for (highlight, shadow) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let mut setting = settings_at(&truth, "highlight_tone", ControlValue::Step(highlight));
            setting.set(key("shadow_tone"), ControlValue::Step(shadow));
            settings.push(setting);
        }
    }
    let config = ControlSynthConfig {
        base: SynthConfig {
            seed: SEED,
            samples_per_image: 160,
            noise_ucs: 0.4,
            exposure_sd: 0.0,
            hint_sd: 0.0,
            wb_sd: 0.0,
            ..SynthConfig::default()
        },
        schema: schema.clone(),
        epoch: 1,
        base_sim: sim(),
        groups: vec![None; settings.len()],
        settings,
        response_scale: 0.0,
        truth_seed: SEED,
    };
    let mut coefficients = Vec::new();
    let mut covariance_sum = Vec::<f64>::new();
    let mut sampling_sum = Vec::<f64>::new();
    let mut parameter_ids = Vec::new();
    let probes = looklab_model::probes::v1();
    let probes: Vec<_> = probes.probes.iter().step_by(16).collect();
    let mut predictions = [Vec::new(), Vec::new(), Vec::new()];
    let mut traces = [0.0; 3];
    for seed in 0..repetitions {
        let mut data =
            crate::synth::controlled_dataset_with_noise_seed(&config, truth.clone(), seed);
        for image in &mut data.images {
            image.intent = ImageIntent::Recipe;
        }
        let input = input(&schema, &data);
        let body = &input.bodies[0];
        let realization = &body.realizations[0];
        let mut calibrated = BodyState::initial(body);
        calibrated.xi = vec![(ExposureModeId(0), 0.0)];
        calibrated.omega = vec![(WbModeClass(0), [0.0; 2])];
        let mut body_state = calibrated.clone();
        let gauge = ComponentGauge {
            designated: looklab_body::BodyId::new(body.id.as_str()).unwrap(),
            exposure_mode: body.default_mode,
            wb_mode: body.default_wb_mode,
            anchored_delta: true,
        };
        let mut states = [RealizationState::initial(realization, data.clip_k)];
        let looks = BTreeMap::from([(realization.target.family.clone(), data.truth_look)]);
        let firmware = BTreeMap::new();
        let contributors = contributors_of(&input.bodies);
        let sigma = vec![libm::log(config.base.noise_ucs); contributors.len()];
        let mut options = options();
        options.body_iterations = 24;
        options.fit.sandwich_correction = true;
        options
            .pinned_sigma
            .extend(contributors.iter().copied().zip(sigma.iter().copied()));
        let lambdas = BTreeMap::from([(realization.target.clone(), StageLambdas::default())]);
        let mut remaining = f64::MAX;
        let mut certified = false;
        for _ in 0..4 {
            let outcome = fit_body_with_modes(
                body,
                &[0],
                &mut states,
                &mut body_state,
                &looks,
                &firmware,
                &gauge,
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
                Some(&calibrated),
            )
            .unwrap();
            let objective = build_body_objective_with_modes(
                body,
                &[0],
                &mut states,
                &mut body_state,
                &gauge,
                false,
                false,
                &options,
                true,
                false,
                &lambdas,
                Some(&calibrated),
            )
            .unwrap();
            let precision = [[0.0; 6]; 6];
            let passes = body_pass_objective(
                &objective,
                body,
                &body_state,
                |slot| &states[slot],
                &looks,
                &firmware,
                &sigma,
                &contributors,
                &options,
                &precision,
                false,
                None,
            )
            .unwrap();
            let layouts: Vec<_> = objective
                .blocks
                .iter()
                .map(|block| block.layout.clone())
                .collect();
            let (shared, local) = body_floors(&objective, &precision, &options, None);
            let report = certify_body_pass(&passes, &layouts, &shared, &local);
            if report.certificate.is_certified_stationary() {
                let mut sampling = Vec::new();
                let estimate = recipe_response_covariance(
                    &objective,
                    body,
                    &body_state,
                    &states[0],
                    &looks,
                    &firmware,
                    &sigma,
                    &contributors,
                    &options,
                    Some(&mut sampling),
                )
                .unwrap()
                .unwrap();
                assert!(estimate.missing.is_empty());
                parameter_ids = objective.blocks[0].problem.parameter_ids.clone();
                covariance_sum.resize(estimate.matrix.len(), 0.0);
                sampling_sum.resize(sampling.len(), 0.0);
                let base = &looks[&realization.target.family];
                let n = parameter_ids.len();
                for (candidate, (highlight, shadow)) in [(true, false), (false, true), (true, true)]
                    .into_iter()
                    .enumerate()
                {
                    let active: Vec<_> = parameter_ids
                        .iter()
                        .enumerate()
                        .filter_map(|(index, id)| {
                            ((highlight && id.control == key("highlight_tone"))
                                || (shadow && id.control == key("shadow_tone")))
                            .then_some(index)
                        })
                        .collect();
                    let predict = |coefficients: &[f64]| {
                        let mut delta = Delta::default();
                        for &index in &active {
                            let id = &parameter_ids[index];
                            delta.add(
                                id.component.layer().unwrap(),
                                id.feature,
                                coefficients[index],
                            );
                        }
                        let look = delta.apply(base).unwrap();
                        probes
                            .iter()
                            .flat_map(|probe| {
                                let ucs = looklab_model::clip::output_encode_clip(
                                    look.eval(probe.xyz),
                                    config.base.space,
                                    config.base.clip_k,
                                );
                                let weight = probe.weight.sqrt();
                                [ucs.j * weight, ucs.a * weight, ucs.b * weight]
                            })
                            .collect::<Vec<_>>()
                    };
                    let mut coefficients = states[0].coefficients.clone();
                    predictions[candidate].push(predict(&coefficients));
                    let mut derivatives = Vec::with_capacity(active.len());
                    for &index in &active {
                        let value = coefficients[index];
                        let step = 1e-5;
                        coefficients[index] = value + step;
                        let plus = predict(&coefficients);
                        coefficients[index] = value - step;
                        let minus = predict(&coefficients);
                        coefficients[index] = value;
                        derivatives.push(
                            plus.iter()
                                .zip(minus)
                                .map(|(a, b)| (a - b) / (2.0 * step))
                                .collect::<Vec<_>>(),
                        );
                    }
                    for (i, &a) in active.iter().enumerate() {
                        for (j, &b) in active.iter().enumerate() {
                            traces[candidate] += sampling[a * n + b]
                                * crate::solve::dot(&derivatives[i], &derivatives[j]);
                        }
                    }
                }
                for (sum, value) in sampling_sum.iter_mut().zip(sampling) {
                    *sum += value;
                }
                for (sum, value) in covariance_sum.iter_mut().zip(estimate.matrix) {
                    *sum += value;
                }
                coefficients.push(states[0].coefficients.clone());
                certified = true;
                break;
            }
            assert!(matches!(outcome.status, BodyStatus::Complete));
        }
        assert!(certified, "recipe replicate {seed} was not certified");
    }
    let n = parameter_ids.len();
    let mean: Vec<_> = (0..n)
        .map(|i| coefficients.iter().map(|row| row[i]).sum::<f64>() / repetitions as f64)
        .collect();
    let empirical = |i: usize, j: usize| {
        coefficients
            .iter()
            .map(|row| (row[i] - mean[i]) * (row[j] - mean[j]))
            .sum::<f64>()
            / (repetitions - 1) as f64
    };
    let stated = |i: usize, j: usize| covariance_sum[i * n + j] / repetitions as f64;
    let sampling = |i: usize, j: usize| sampling_sum[i * n + j] / repetitions as f64;
    let mut pooled = (0.0, 0.0);
    let weight: f64 = probes.iter().map(|probe| probe.weight).sum();
    for i in 0..n {
        let observed = empirical(i, i);
        let estimated = sampling(i, i);
        assert!(stated(i, i) >= estimated);
        eprintln!(
            "{} feature {} variance: total {}, sampling {estimated}, empirical {observed}",
            parameter_ids[i].control,
            parameter_ids[i].feature,
            stated(i, i)
        );
        pooled.0 += estimated;
        pooled.1 += observed;
    }
    let ratio = pooled.0 / pooled.1;
    eprintln!(
        "pooled sampling variance ratio {ratio}, stated {}, empirical {}",
        pooled.0 / n as f64,
        pooled.1 / n as f64
    );
    for (candidate, rows) in predictions.iter().enumerate() {
        let empirical: f64 = (0..rows[0].len())
            .map(|i| {
                let mean = rows.iter().map(|row| row[i]).sum::<f64>() / repetitions as f64;
                rows.iter()
                    .map(|row| (row[i] - mean) * (row[i] - mean))
                    .sum::<f64>()
            })
            .sum::<f64>()
            / (repetitions - 1) as f64
            / weight;
        let stated = traces[candidate] / repetitions as f64 / weight;
        let ratio = stated / empirical;
        eprintln!(
            "candidate {candidate} variance ratio {ratio}, stated {stated}, empirical {empirical}"
        );
        assert!(
            (0.5..=2.0).contains(&ratio),
            "candidate {candidate} response variance ratio {ratio}"
        );
    }
}

#[cfg(feature = "long-tests")]
fn fitted_model(fit: &HierarchicalFit) -> &ControlResponseModel {
    fit.realizations[0]
        .model
        .as_ref()
        .expect("the realization carries a control response")
}

#[cfg(feature = "long-tests")]
fn stored_values(model: &ControlResponseModel) -> Vec<(ControlKey, ControlValue)> {
    let mut out: Vec<(ControlKey, ControlValue)> = Vec::new();
    for control in &model.controls {
        out.extend(
            control
                .values
                .iter()
                .map(|value| (control.key.clone(), value.value.clone())),
        );
    }
    for control in &model.wb.controls {
        out.extend(
            control
                .values
                .iter()
                .map(|value| (control.key.clone(), value.value.clone())),
        );
    }
    out
}

#[cfg(feature = "long-tests")]
#[test]
fn recipe_only_response_does_not_move_native_look_with_stated_ec() {
    let schema = schema();
    let zero = zero_model(&schema);
    let native = settings_at(&zero, "exposure_compensation", ControlValue::Step(3));
    let mut recipe = native.clone();
    recipe.set(key("color"), ControlValue::Step(2));
    let data = dataset(
        &schema,
        zero,
        vec![
            native.clone(),
            native.clone(),
            native.clone(),
            native,
            recipe,
        ],
    );
    let mut with = input(&schema, &data);
    let realization = &mut with.bodies[0].realizations[0];
    realization
        .images
        .last_mut()
        .expect("recipe image")
        .image
        .intent = ImageIntent::Recipe;
    let mut without = with.clone();
    let realization = &mut without.bodies[0].realizations[0];
    realization.images.pop().expect("recipe image");
    realization.model = None;

    let mut options = options();
    options.fit.max_sweeps = 3;
    options.fit.sweep_budget = 40_000.0;
    options.outer_iterations = 1;
    options.body_iterations = 1;
    let without = fit_hierarchical(&without, &options).expect("native fit");
    let with = fit_hierarchical(&with, &options).expect("recipe fit");
    let prior = Look::colorimetric_spline().expect("prior");
    assert!(
        without.families[0]
            .look
            .coef_vector()
            .iter()
            .zip(prior.coef_vector())
            .any(|(fitted, prior)| (*fitted - prior).abs() > 0.001),
        "native captures must move the estimate",
    );
    assert_eq!(
        without.families[0].look.coef_vector(),
        with.families[0].look.coef_vector(),
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn a_realization_at_one_non_default_value_certifies_and_is_unsupported_at_reference() {
    let schema = schema();
    let zero = zero_model(&schema);
    let color = value_of(&zero, "color", "2");
    let mut truth = zero.clone();
    let control = truth
        .controls
        .iter_mut()
        .find(|entry| entry.key == key("color"))
        .expect("color");
    let response = control
        .values
        .iter_mut()
        .find(|value| value.value == color)
        .expect("color +2");
    response.delta.add(LayerKind::Chroma, 1, 0.15);
    let fit = fit_hierarchical(
        &input(
            &schema,
            &dataset(
                &schema,
                truth,
                vec![settings_at(&zero, "color", color.clone()); IMAGES],
            ),
        ),
        &options(),
    )
    .expect("the fit completes");

    assert!(
        fit.diagnostics.converged,
        "the joint refinement certifies: {:?}",
        fit.diagnostics.limitations
    );
    let model = fitted_model(&fit);
    assert_eq!(stored_values(model), vec![(key("color"), color)]);
    assert!(!model.support.reference_supported(&key("color")));
    assert_eq!(model.support.unsupported_at_reference(), vec![key("color")]);
}

/// A realization with a true colour +2 chroma response and five captures: two at default
/// settings, two at colour +2, and a fifth at colour +2 or at default settings.
#[cfg(feature = "long-tests")]
struct ThinArmCase {
    data: ControlledDataset,
    /// The fifth capture on the reference firmware.
    relabelled: HierInput,
    /// The fifth capture as the only capture of a second version.
    thin_arm: HierInput,
    thin: FirmwareId,
    at_response: Settings,
}

#[cfg(feature = "long-tests")]
fn thin_arm_case(thin_at_response_setting: bool) -> ThinArmCase {
    let schema = schema();
    let zero = zero_model(&schema);
    let color = value_of(&zero, "color", "2");
    let mut truth = zero.clone();
    let control = truth
        .controls
        .iter_mut()
        .find(|entry| entry.key == key("color"))
        .expect("color");
    let default = control.default.clone();
    control
        .values
        .iter_mut()
        .find(|value| value.value == color)
        .expect("color +2")
        .delta
        .add(LayerKind::Chroma, 1, 0.15);
    let at_response = settings_at(&zero, "color", color);
    let at_default = settings_at(&zero, "color", default);
    let thin_settings = if thin_at_response_setting {
        at_response.clone()
    } else {
        at_default.clone()
    };
    let data = dataset(
        &schema,
        truth,
        vec![
            at_default.clone(),
            at_default,
            at_response.clone(),
            at_response.clone(),
            thin_settings,
        ],
    );
    let relabelled = input(&schema, &data);
    let mut thin_arm = relabelled.clone();
    let thin = FirmwareId::new(schema.body.clone(), ControlEpochId::new(1), "1.1")
        .expect("firmware identity");
    thin_arm.bodies[0].realizations[0].images[4].firmware = thin.clone();
    ThinArmCase {
        data,
        relabelled,
        thin_arm,
        thin,
        at_response,
    }
}

/// Probe-mean UCS ΔE between the fitted and true colour +2 renders, both on the truth Look, over
/// the v1 probe set.
#[cfg(feature = "long-tests")]
fn response_error(case: &ThinArmCase, fit: &HierarchicalFit) -> f64 {
    let render = |model: &ControlResponseModel| {
        let (delta, _) = model.delta(&case.at_response);
        delta
            .apply(&case.data.truth_look)
            .expect("a chroma response applies")
    };
    let truth = render(&case.data.truth_model);
    let look = render(fitted_model(fit));
    let probes = looklab_model::probes::v1();
    probes
        .probes
        .iter()
        .map(|probe| looklab_color::ucs::delta_e_ucs(look.eval(probe.xyz), truth.eval(probe.xyz)))
        .sum::<f64>()
        / probes.probes.len() as f64
}

/// How much worse, in probe-mean ΔE against the true colour +2 response, the fit with the fifth
/// capture as a one-capture firmware arm may be than the fit with it on the reference firmware.
/// Basis, five seeds (`SEED`, 1, 2, 3, 4) per condition, thin arm minus relabelled:
/// fifth capture at colour +2: −0.007, +0.014, −0.022, +0.023, +0.000 (mean +0.001, SD 0.018);
/// at default settings: −0.001, −0.003, −0.030, +0.059, −0.006 (mean +0.004, SD 0.033).
/// The margin is about three SD of the wider condition and 1.7 times the worst seed.
#[cfg(feature = "long-tests")]
const THIN_ARM_MARGIN_DE: f64 = 0.10;

/// The one-capture arm leaves the control response recovered as well as relabelling the capture
/// would, and stays estimated without resolving (docs/02 §4.2).
#[cfg(feature = "long-tests")]
fn assert_a_thin_arm_keeps_the_control_response(thin_at_response_setting: bool) {
    let case = thin_arm_case(thin_at_response_setting);
    let fit = |input: &HierInput| fit_hierarchical(input, &options()).expect("the fit completes");
    let (relabelled, thin_arm) = (fit(&case.relabelled), fit(&case.thin_arm));
    let (relabelled_de, thin_arm_de) = (
        response_error(&case, &relabelled),
        response_error(&case, &thin_arm),
    );
    assert!(
        thin_arm_de <= relabelled_de + THIN_ARM_MARGIN_DE,
        "thin arm {thin_arm_de:.3} against relabelled {relabelled_de:.3}"
    );
    let arm = thin_arm
        .firmware_arms
        .iter()
        .find(|(key, _)| key.firmware == case.thin)
        .map(|(_, arm)| arm);
    assert!(
        matches!(
            arm,
            Some(FirmwareArm::Estimated { evidence, .. })
                if evidence.training_identification
                    == looklab_schema::TrainingIdentification::NotResolved {
                        reason: looklab_schema::NotResolvedReason::SingleUnit,
                    }
        ),
        "{arm:?}"
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn a_one_capture_firmware_arm_at_the_response_setting_keeps_the_control_response() {
    assert_a_thin_arm_keeps_the_control_response(true);
}

#[cfg(feature = "long-tests")]
#[test]
fn a_one_capture_firmware_arm_at_default_settings_keeps_the_control_response() {
    assert_a_thin_arm_keeps_the_control_response(false);
}

#[cfg(feature = "long-tests")]
const DR200_EV: f64 = 0.6;

#[cfg(feature = "long-tests")]
fn dynamic_range_data(dr100_images: usize) -> (ControlSchema, ControlledDataset) {
    let schema = schema();
    let zero = zero_model(&schema);
    let dr200 = value_of(&zero, "dynamic_range", "dr200");
    let mut truth = zero.clone();
    for mode in &mut truth.exposure.modes {
        if mode.value == dr200 {
            mode.ev = DR200_EV;
        }
    }
    let control = truth
        .controls
        .iter_mut()
        .find(|entry| entry.key == key("dynamic_range"))
        .expect("dynamic range");
    let dr100 = control.default.clone();
    let response = control
        .values
        .iter_mut()
        .find(|value| value.value == dr200)
        .expect("dr200");
    response
        .delta
        .add(LayerKind::Tone, TONE_ANCHORED.start + 15, -1.5);
    let mut settings = vec![settings_at(&zero, "dynamic_range", dr100); dr100_images];
    settings.extend(vec![
        settings_at(&zero, "dynamic_range", dr200.clone());
        IMAGES
    ]);
    let data = dataset(&schema, truth, settings);
    (schema, data)
}

#[cfg(feature = "long-tests")]
fn fit_dynamic_range(dr100_images: usize) -> (HierarchicalFit, ControlledDataset) {
    let (schema, data) = dynamic_range_data(dr100_images);
    let zero = zero_model(&schema);
    let dr200 = value_of(&zero, "dynamic_range", "dr200");
    let fit = fit_hierarchical(&input(&schema, &data), &options()).expect("the fit completes");

    assert!(
        fit.diagnostics.converged,
        "the joint refinement certifies: {:?}",
        fit.diagnostics.limitations
    );
    let model = fitted_model(&fit);
    assert_eq!(
        stored_values(model),
        vec![(key("dynamic_range"), dr200.clone())]
    );
    let (delta, _) = model.delta(&settings_at(&zero, "dynamic_range", dr200));
    let mid_grey = ToneBasis::new().values(0.0);
    let mut offset = 0.0;
    for layer in &delta.layers {
        assert_eq!(layer.layer, LayerKind::Tone);
        for (feature, value) in &layer.entries {
            let vector = looklab_model::realization::layer_feature(LayerKind::Tone, *feature);
            offset += value
                * (vector[0]
                    + vector[1..]
                        .iter()
                        .zip(mid_grey)
                        .map(|(coefficient, weight)| coefficient * weight)
                        .sum::<f64>());
        }
    }
    assert!(
        offset.abs() < 1e-12,
        "the dr200 tone response moves mid grey by {offset}"
    );
    (fit, data)
}

#[cfg(feature = "long-tests")]
#[test]
fn an_exposure_mode_control_without_default_images_is_prior_decided_at_reference() {
    let (fit, _) = fit_dynamic_range(0);
    let model = fitted_model(&fit);
    assert!(!model.support.reference_supported(&key("dynamic_range")));
    assert_eq!(
        model.support.unsupported_at_reference(),
        vec![key("dynamic_range")]
    );
}

/// The family owns the common exposure origin and the free mode owns its nuisance mean.
#[cfg(feature = "long-tests")]
#[test]
fn calibration_release_owns_family_and_free_mode_exposure_origins() {
    let (schema, data) = dynamic_range_data(2);
    let input = input(&schema, &data);
    let native = fit_native(&input, &options(), None, scoped::NativeMode::Calibration)
        .expect("native calibration");
    assert!(
        native.post.joint_converged,
        "{:?}",
        native.post.joint_reports
    );
    let body = &native.post.body_states[0];
    let state = &native.post.realization_states[0];
    let mean_error = |mode: ExposureModeId| {
        let xi = body.xi(mode);
        let errors: Vec<f64> = data
            .images
            .iter()
            .zip(&state.nuisances)
            .zip(&data.exposures)
            .filter(|((image, _), _)| image.exposure_mode == mode)
            .map(|((_, nuisance), truth)| xi + nuisance[0] - truth)
            .collect();
        errors.iter().sum::<f64>() / errors.len() as f64
    };
    let dr200 = data.images.last().expect("a dr200 image").exposure_mode;
    for mode in [ExposureModeId(0), dr200] {
        let displacements: Vec<_> = data
            .images
            .iter()
            .zip(&state.nuisances)
            .filter(|(image, _)| image.exposure_mode == mode)
            .map(|(image, nuisance)| nuisance[0] - image.exposure_hint)
            .collect();
        let mean = displacements.iter().sum::<f64>() / displacements.len() as f64;
        assert!(mean.abs() < 1e-10, "mode {} nuisance mean {mean}", mode.0);
    }
    let contrast = mean_error(dr200) - mean_error(ExposureModeId(0));
    assert!(
        contrast.abs() < 0.15,
        "the dr200 − dr100 exposure contrast is off by {contrast} EV"
    );
}

#[test]
fn nominal_dr200_prior_recovers_the_offset_on_sparse_captures() {
    let schema = schema();
    let zero = zero_model(&schema);
    let dr100 = zero
        .controls
        .iter()
        .find(|control| control.key == key("dynamic_range"))
        .unwrap()
        .default
        .clone();
    let dr200 = value_of(&zero, "dynamic_range", "dr200");
    let mut truth = zero.clone();
    for mode in &mut truth.exposure.modes {
        if mode.value == dr200 {
            mode.ev = 1.0;
        }
    }
    let mut settings = vec![settings_at(&zero, "dynamic_range", dr100); 2];
    settings.push(settings_at(&zero, "dynamic_range", dr200));
    let mut data = controlled_dataset_with(
        &ControlSynthConfig {
            base: SynthConfig {
                seed: SEED,
                samples_per_image: 40,
                noise_ucs: 0.2,
                exposure_sd: 0.0,
                hint_sd: 0.0,
                wb_sd: 0.0,
                ..SynthConfig::default()
            },
            schema: schema.clone(),
            epoch: 1,
            base_sim: sim(),
            groups: vec![None; settings.len()],
            settings,
            response_scale: 0.0,
            truth_seed: SEED,
        },
        truth,
    );
    let mode = data.images.last().unwrap().exposure_mode;
    let mut options = options();
    options.fit.n_eff = 2.0;
    let estimate = |data: &ControlledDataset| {
        let native = fit_native(
            &input(&schema, data),
            &options,
            None,
            scoped::NativeMode::Calibration,
        )
        .expect("native calibration");
        assert!(
            native.post.joint_converged,
            "{:?}",
            native.post.joint_reports
        );
        native.post.body_states[0].xi(mode)
    };
    let nominal_centred = estimate(&data);
    for image in &mut data.images {
        image.nominal_mode_offset = Default::default();
    }
    let zero_centred = estimate(&data);
    assert!(
        (nominal_centred - 1.0).abs() < 0.03 && nominal_centred - zero_centred > 0.02,
        "nominal {nominal_centred}, zero {zero_centred}"
    );
}

#[test]
fn equal_body_and_capture_wb_scales_preserve_the_hierarchical_fit() {
    let input = crate::synth::multi_body(&crate::synth::MultiBodyConfig {
        bodies: 1,
        images_per_body: 2,
        samples_per_image: 12,
        look_families: 1,
        exposure_modes: 1,
        wb_modes: 2,
        ..crate::synth::MultiBodyConfig::default()
    })
    .body_data();
    let mut options = options();
    options.fit.max_sweeps = 1;
    options.outer_iterations = 1;
    options.body_iterations = 1;
    let default_fit = fit_hierarchical(&input, &options).unwrap();
    options.fit.capture_wb_prior_sd = crate::CaptureWbPriorSd(0.02);
    options.fit.body_wb_prior_sd = crate::BodyWbPriorSd(0.02);
    let equal_scale_fit = fit_hierarchical(&input, &options).unwrap();
    assert_eq!(
        postcard::to_allocvec(&default_fit.state).unwrap(),
        postcard::to_allocvec(&equal_scale_fit.state).unwrap(),
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn a_resumed_fit_reaches_the_uninterrupted_estimate() {
    let schema = schema();
    let zero = zero_model(&schema);
    let color = value_of(&zero, "color", "2");
    let default = zero
        .controls
        .iter()
        .find(|entry| entry.key == key("color"))
        .expect("color")
        .default
        .clone();
    // Default images identify the control response at color +2.
    let mut settings = vec![settings_at(&zero, "color", default); 2];
    settings.extend(vec![settings_at(&zero, "color", color); IMAGES]);
    let samples_per_pass = (settings.len() * SAMPLES) as f64;
    let input = input(&schema, &dataset(&schema, zero.clone(), settings));
    let uninterrupted = fit_hierarchical(&input, &options()).expect("the fit completes");
    assert!(uninterrupted.diagnostics.converged);

    // Stop short of the uninterrupted fit's work, then resume once under a different budget.
    let mut short = options();
    short.fit.sweep_budget = 0.9 * uninterrupted.diagnostics.evaluations as f64 * samples_per_pass;
    let interrupted = fit_hierarchical(&input, &short).expect("the interrupted fit returns");
    assert!(!interrupted.diagnostics.converged);
    let mut resumed_options = options();
    resumed_options.resume = Some(interrupted.state);
    let resumed = fit_hierarchical(&input, &resumed_options).expect("the resumed fit completes");
    assert!(resumed.diagnostics.converged);

    // Each certified fit is within the 1e-3-nat certificate of the optimum, a small fraction
    // of a probe's posterior sd, so the two estimates differ by at most that fraction.
    let probes = looklab_model::probes::v1().probes;
    let uncertainty = &uninterrupted.families[0].probes.probes;
    assert_eq!(uncertainty.len(), probes.len());
    let worst = |a: &Look, b: &Look| {
        probes
            .iter()
            .zip(uncertainty)
            .map(|(probe, estimate)| {
                let left = a.eval(probe.xyz);
                let right = b.eval(probe.xyz);
                let (dj, da, db) = (left.j - right.j, left.a - right.a, left.b - right.b);
                (dj * dj + da * da + db * db).sqrt() / estimate.sigma_de
            })
            .fold(0.0_f64, f64::max)
    };
    let family = |fit: &HierarchicalFit| fit.families[0].look.clone();
    let family_distance = worst(&family(&uninterrupted), &family(&resumed));
    assert!(
        family_distance < 0.25,
        "family Looks differ by {family_distance} probe sd"
    );
    let realized = |fit: &HierarchicalFit| {
        looklab_model::realization::realize(
            &fit.families[0].look,
            Some(fitted_model(fit)),
            &input.bodies[0].realizations[0]
                .images
                .last()
                .expect("a color +2 image")
                .image
                .settings,
            looklab_model::realization::ExposureInput::CapturedRaw,
        )
        .expect("realizes")
        .look
    };
    let realized_distance = worst(&realized(&uninterrupted), &realized(&resumed));
    assert!(
        realized_distance < 0.25,
        "realized Looks differ by {realized_distance} probe sd"
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn a_member_recovers_the_roughness_penalized_component_at_its_own_pin() {
    let schema = schema();
    let mut truth = zero_model(&schema);
    let color = truth
        .controls
        .iter_mut()
        .find(|control| control.key == key("color"))
        .unwrap();
    for (step, amount) in [(1, -0.12), (2, 0.2)] {
        color
            .values
            .iter_mut()
            .find(|value| value.value == ControlValue::Step(step))
            .unwrap()
            .delta
            .add(LayerKind::Chroma, 1, amount);
    }
    let defaults = zero_model(&schema);
    let settings: Vec<_> = [0, 1, 2, 0]
        .into_iter()
        .map(|step| settings_at(&defaults, "color", ControlValue::Step(step)))
        .collect();
    let data = dataset_with_samples(&schema, truth, settings, 12, Some([42; 16]));
    let mut component = input(&schema, &data);
    let first = &mut component.bodies[0];
    for (index, tag) in first.realizations[0].images.iter_mut().enumerate() {
        tag.image.trust_weight = 0.7;
        tag.image.capture_id = Some(crate::CaptureId::Image([index as u8; 16]));
    }
    let mut other = first.clone();
    other.id = BodyId::new("test/other").unwrap();
    other.realizations[0].id.body = other.id.clone();
    other.realizations[0].model = None;
    other.realizations[0]
        .images
        .retain(|tag| tag.image.settings.get(&key("color")) == Some(&ControlValue::Step(0)));
    for (index, tag) in other.realizations[0].images.iter_mut().enumerate() {
        tag.firmware.body = other.id.clone();
        tag.image.contributor = ContributorId(1);
        tag.image.trust_weight = 0.8;
        tag.image.capture_id = Some(crate::CaptureId::Image([128 + index as u8; 16]));
    }
    component.bodies.push(other);
    let mut options = options();
    options.fit.initial_lambdas.response_chroma = 400.0;
    options.fit.identity_scale = 1e3;
    options.outer_iterations = 1;
    options.fit.max_sweeps = 24;
    let joint = fit_hierarchical(&component, &options).expect("joint fit");
    assert!(
        joint
            .diagnostics
            .family_certificate
            .is_some_and(|report| report.certificate.is_certified_stationary()),
        "{:?}",
        joint.diagnostics.family_certificate
    );
    let family = &joint.families[0];
    let body = &component.bodies[0];
    let subject = &body.realizations[0].id;
    let joint_point = joint
        .state
        .realizations
        .iter()
        .find(|entry| &entry.id == subject)
        .unwrap();
    let conditional = HierInput {
        families: vec![FamilyData::pinned(
            family.target.clone(),
            family.look.clone(),
        )],
        bodies: vec![body.clone()],
    };
    options.body_pin = BodyPin::Native(vec![BodyResume {
        id: body.id.clone(),
        state: joint.body_warm(&body.id).unwrap(),
    }]);
    let joint_states: Vec<_> = component
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .map(|realization| {
            let warm = &joint
                .state
                .realizations
                .iter()
                .find(|entry| entry.id == realization.id)
                .unwrap()
                .state;
            RealizationState::from_warm(warm, realization)
        })
        .collect();
    options.pinned_native_exposures = pin_native_exposures(
        &component,
        &state_indices(&component.bodies),
        &joint_states,
        &options.fit,
    );
    assert!(matches!(
        fit_realizations(
            &HierInput {
                families: conditional.families.clone(),
                bodies: component.bodies.clone()
            },
            &options
        ),
        Err(FitError::MultiBodyPinnedExposure { .. })
    ));
    options.pinned_native_exposures.clear();
    options.pinned_captures = body.realizations[0]
        .images
        .iter()
        .zip(&joint_point.state.nuisances)
        .map(|(tag, nuisance)| crate::CaptureNuisance {
            id: tag.image.capture_id.unwrap(),
            exposure: nuisance.exposure,
            wb_log_r: nuisance.wb_log_r,
            wb_log_b: nuisance.wb_log_b,
            covariance: [[0.0; 3]; 3],
        })
        .collect();
    options.firmware = joint.state.firmware;
    options.pinned_sigma = joint.estimated_noise;
    options
        .pinned_lambdas
        .insert(family.target.clone(), family.lambdas);
    let own = fit_realizations(&conditional, &options).expect("conditional fit");
    assert!(
        own.numerically_publishable(),
        "{:?}",
        own.diagnostics.limitations
    );
    assert!(own.diagnostics.sample_exclusions.is_empty());
    let loss = |point| {
        realization_objective_nats(&conditional, &options, point, FitStage::Native).unwrap()
    };
    let joint_loss = loss(std::slice::from_ref(joint_point));
    let own_loss = loss(&own.state.realizations);
    assert!(
        (joint_loss - own_loss).abs() <= fit::STATIONARY_DECREMENT_NATS,
        "conditional objective at joint {joint_loss} and cold conditional {own_loss}, bounds {:?} and {:?}",
        joint
            .diagnostics
            .family_certificate
            .and_then(|report| report.bounds),
        own.diagnostics
            .native_body_certificate
            .and_then(|report| report.bounds),
    );
    let fitted = &own.state.realizations[0].state;
    let squared = |difference: f64, sd| (difference / sd) * (difference / sd);
    let mut distance = squared(
        joint_point.state.clip_k - fitted.clip_k,
        options.fit.clip_prior.1,
    );
    for (joint, conditional) in joint_point.state.nuisances.iter().zip(&fitted.nuisances) {
        distance += squared(
            joint.exposure - conditional.exposure,
            options.fit.exposure_prior_sd,
        );
        distance += squared(
            joint.wb_log_r - conditional.wb_log_r,
            options.fit.capture_wb_prior_sd.0,
        );
        distance += squared(
            joint.wb_log_b - conditional.wb_log_b,
            options.fit.capture_wb_prior_sd.0,
        );
    }
    assert!(
        0.5 * distance <= fit::STATIONARY_DECREMENT_NATS,
        "clip and nuisance displacement: {distance}"
    );
    let differences = |fit: &RealizationFit| {
        joint_point
            .state
            .coefficients
            .iter()
            .zip(&fit.state.realizations[0].state.coefficients)
            .map(|(joint, own)| (joint - own).abs())
            .fold(0.0, f64::max)
    };
    let roughness_on = differences(&own);
    assert!(
        roughness_on < 0.01,
        "CRM difference at own pin: {roughness_on}"
    );

    let lambda = options.pinned_lambdas.get_mut(&family.target).unwrap();
    lambda.response_chroma = 0.0;
    options.resume = Some(own.state);
    assert!(matches!(
        fit_realizations(&conditional, &options),
        Err(FitError::ResumeMismatch)
    ));
    options.resume = None;
    let no_roughness = fit_realizations(&conditional, &options).expect("unpenalized response fit");
    assert!(
        no_roughness.numerically_publishable(),
        "{:?}",
        no_roughness.diagnostics.limitations
    );
    let roughness_off = differences(&no_roughness);
    assert!(
        roughness_off > 0.01 && roughness_off > 4.0 * roughness_on,
        "CRM difference with roughness {roughness_on}, without {roughness_off}"
    );
}
