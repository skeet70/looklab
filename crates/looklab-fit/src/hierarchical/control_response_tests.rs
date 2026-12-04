// SPDX-License-Identifier: AGPL-3.0-or-later
//! Control-response ownership in the hierarchical native stage (docs/02 §4.2, §4.3).

use super::*;
use crate::synth::{ControlSynthConfig, ControlledDataset, SynthConfig, controlled_dataset_with};
use looklab_body::BodyPrior;
use looklab_model::basis::ToneBasis;
use looklab_model::realization::{ControlValue, LayerKind, Settings, TONE_ANCHORED};
use looklab_schema::{ControlKey, ControlSchema, SimKey, TargetVersion};

const SEED: u64 = 0x0c0f_7e57;
const IMAGES: usize = 4;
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

fn dataset(
    schema: &ControlSchema,
    truth: ControlResponseModel,
    settings: Vec<Settings>,
) -> ControlledDataset {
    let groups = vec![None; settings.len()];
    controlled_dataset_with(
        &ControlSynthConfig {
            base: SynthConfig {
                seed: SEED,
                samples_per_image: SAMPLES,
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

fn fitted_model(fit: &HierarchicalFit) -> &ControlResponseModel {
    fit.realizations[0]
        .model
        .as_ref()
        .expect("the realization carries a control response")
}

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

const DR200_EV: f64 = 0.6;

/// Fits `IMAGES` images at dr200 and `dr100_images` at the default dr100, with a true
/// dr200 exposure offset of `DR200_EV` and a tone response; asserts the joint refinement
/// certifies and the dr200 tone response leaves mid grey to ξ (docs/02 §2.1).
fn fit_dynamic_range(dr100_images: usize) -> (HierarchicalFit, ControlledDataset) {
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

/// The data fix each image's total exposure `ξ + x_i` up to one shift common to the body's
/// images, which the Look tone absorbs, so the dr200 − dr100 contrast is identified and ξ
/// alone is not (docs/02 §4).
#[test]
fn default_mode_images_identify_the_exposure_mode_contrast() {
    let (fit, data) = fit_dynamic_range(2);
    assert!(
        fitted_model(&fit)
            .support
            .reference_supported(&key("dynamic_range"))
    );
    let mean_error = |mode: ExposureModeId| {
        let xi = fit.bodies[0]
            .exposure
            .iter()
            .find(|entry| entry.mode == mode)
            .map_or(0.0, |entry| entry.offset);
        let errors: Vec<f64> = data
            .images
            .iter()
            .zip(&fit.realizations[0].images)
            .zip(&data.exposures)
            .filter(|((image, _), _)| image.exposure_mode == mode)
            .map(|((_, nuisance), truth)| xi + nuisance.exposure - truth)
            .collect();
        errors.iter().sum::<f64>() / errors.len() as f64
    };
    let dr200 = data.images.last().expect("a dr200 image").exposure_mode;
    let contrast = mean_error(dr200) - mean_error(ExposureModeId(0));
    assert!(
        contrast.abs() < 0.15,
        "the dr200 − dr100 exposure contrast is off by {contrast} EV"
    );
}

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
    // Default images pin the family Look and the control selects no exposure mode, so no
    // prior-decided direction separates the two estimates.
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
