// SPDX-License-Identifier: AGPL-3.0-or-later
#![cfg(feature = "synth")]
#![allow(clippy::disallowed_types)]
// The long recovery cases are compiled only for the pre-release tier.
#![cfg_attr(not(feature = "long-tests"), allow(dead_code, unused_imports))]

use looklab_color::{Rgb, RgbSpace};
use looklab_fit::synth::{
    ControlSynthConfig, SynthConfig, controlled_dataset, controlled_dataset_with,
    localized_hue_model, random_control_model, random_settings,
};
use looklab_fit::{
    ControlValue, FitImage, FitOptions, ImageIntent, Settings, estimate_controlled, fit_controlled,
};
use looklab_model::output_encode_clip;
use looklab_model::realization::{ExposureInput, realize};
use looklab_model::solve::ucs_of_xyz;
use looklab_schema::{ControlKey, SimKey, validate_control_schema};
use rand_chacha::rand_core::SeedableRng;

const SCHEMA: &str = include_str!("../../../data/bodies/fujifilm-x-t5.yaml");

fn schema() -> looklab_schema::ControlSchema {
    validate_control_schema(SCHEMA).expect("body schema validates")
}

fn sim() -> SimKey {
    SimKey::new("classic_chrome").expect("sim key")
}

fn key(name: &str) -> ControlKey {
    ControlKey::new(name).expect("control key")
}

fn step(name: &str, value: i64, settings: &mut Settings) {
    settings.set(key(name), ControlValue::Step(value));
}

fn name(name: &str, value: &str, settings: &mut Settings) {
    settings.set(
        key(name),
        ControlValue::Enum(looklab_schema::EnumValue::new(value).expect("enum value")),
    );
}

fn library_settings() -> Vec<Settings> {
    let mut all = Vec::new();
    for _ in 0..6 {
        all.push(Settings::new());
    }
    for (control, value) in [
        ("color", 2),
        ("color", -2),
        ("color", 4),
        ("color", -4),
        ("highlight_tone", 2),
        ("highlight_tone", -2),
        ("highlight_tone", 4),
        ("highlight_tone", -4),
        ("shadow_tone", 3),
        ("shadow_tone", -3),
        ("shadow_tone", 4),
        ("shadow_tone", -4),
        ("wb_shift_r", 4),
        ("wb_shift_r", 6),
        ("wb_shift_b", -4),
        ("wb_shift_b", -6),
    ] {
        let mut settings = Settings::new();
        step(control, value, &mut settings);
        all.push(settings);
    }
    for mode in ["dr200", "dr400"] {
        let mut settings = Settings::new();
        name("dynamic_range", mode, &mut settings);
        all.push(settings);
    }
    for effect in ["weak", "strong"] {
        let mut settings = Settings::new();
        name("color_chrome_effect", effect, &mut settings);
        all.push(settings);
        let mut settings = Settings::new();
        name("color_chrome_fx_blue", effect, &mut settings);
        all.push(settings);
    }
    all
}

fn group_settings() -> Vec<Settings> {
    let mut all = Vec::new();
    let mut settings = Settings::new();
    step("color", 3, &mut settings);
    step("highlight_tone", 4, &mut settings);
    all.push(settings);
    let mut settings = Settings::new();
    step("color", -3, &mut settings);
    step("shadow_tone", 4, &mut settings);
    step("wb_shift_r", 6, &mut settings);
    all.push(settings);
    let mut settings = Settings::new();
    name("dynamic_range", "dr400", &mut settings);
    name("color_chrome_effect", "strong", &mut settings);
    step("exposure_compensation", 3, &mut settings);
    all.push(settings);
    let mut settings = Settings::new();
    step("color", 4, &mut settings);
    name("color_chrome_fx_blue", "weak", &mut settings);
    step("wb_shift_b", -6, &mut settings);
    all.push(settings);
    all
}

fn config() -> ControlSynthConfig {
    let schema = schema();
    let mut settings = library_settings();
    settings.extend(group_settings());
    let mut groups = vec![None; library_settings().len()];
    groups.extend(vec![Some([7; 16]); group_settings().len()]);
    ControlSynthConfig {
        base: SynthConfig {
            seed: 0x2211,
            images: settings.len(),
            samples_per_image: 120,
            noise_ucs: 0.4,
            clip_k: 0.03,
            ..SynthConfig::default()
        },
        schema,
        epoch: 1,
        base_sim: sim(),
        settings,
        groups,
        response_scale: 0.08,
        truth_seed: 0x3311,
    }
}

fn options() -> FitOptions {
    FitOptions {
        seed: 0x5511,
        fit_residual: false,
        max_sweeps: 24,
        ..FitOptions::default()
    }
}

fn prediction_error(
    look: &looklab_model::Look,
    model: &looklab_model::realization::ControlResponseModel,
    image: &FitImage,
    settings: &Settings,
    exposure: f64,
    wb: [f64; 2],
) -> Vec<f64> {
    let realization =
        realize(look, Some(model), settings, ExposureInput::CapturedRaw).expect("realizes");
    let space = match image.samples.header().output_space {
        looklab_samples::OutputSpace::Srgb => RgbSpace::Srgb,
        looklab_samples::OutputSpace::AdobeRgb => RgbSpace::AdobeRgb,
    };
    let scale = libm::pow(2.0, exposure + realization.exposure_ev);
    let gain = [
        realization.wb_gain[0] * libm::exp(wb[0]),
        realization.wb_gain[1],
        realization.wb_gain[2] * libm::exp(wb[1]),
    ];
    let mut errors = Vec::new();
    for (in_rgb, out_rgb) in image.samples.in_rgb().iter().zip(image.samples.out_rgb()) {
        let cam = [
            f64::from(in_rgb[0]) * gain[0] * scale,
            f64::from(in_rgb[1]) * gain[1] * scale,
            f64::from(in_rgb[2]) * gain[2] * scale,
        ];
        let xyz = looklab_color::Xyz::from_array(image.transform.mul_vec(cam));
        let predicted =
            output_encode_clip(realization.look.eval(xyz), space, realization.look.clip.k);
        let target = ucs_of_xyz(space.rgb_linear_to_xyz(Rgb::from_array(out_rgb.map(f64::from))));
        errors.push(looklab_color::ucs::delta_e_ucs(predicted, target));
    }
    errors
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn trace(probe: &looklab_fit::ProbeUncertainty) -> f64 {
    probe
        .probes
        .iter()
        .map(|probe| probe.covariance[0][0] + probe.covariance[1][1] + probe.covariance[2][2])
        .sum()
}

fn assert_main_certified(fit: &looklab_fit::FitResult) {
    assert!(
        fit.diagnostics
            .stationarity
            .as_ref()
            .is_some_and(|report| report.certificate.is_certified_stationary()),
        "main fit did not certify: {:?}",
        fit.diagnostics.stationarity,
    );
}

#[cfg(feature = "full-scale")]
#[test]
#[ignore = "held-out vs sweep diagnostic; run with --ignored --nocapture"]
fn held_out_vs_sweeps() {
    let config = config();
    let held_out = group_settings();
    let library = library_settings();
    let dataset = controlled_dataset(&config);
    let train = &dataset.images[..library.len()];
    for max_sweeps in [1usize, 2, 3, 4] {
        let fit_options = FitOptions {
            max_sweeps,
            ..options()
        };
        let result = fit_controlled(train, &dataset.schema, 1, &sim(), &fit_options).expect("fit");
        let model = result
            .control_response
            .as_ref()
            .expect("model")
            .model
            .clone();
        let mut held = Vec::new();
        for (index, settings) in held_out.iter().enumerate() {
            let image = &dataset.images[library.len() + index];
            held.extend(prediction_error(
                &result.look,
                &model,
                image,
                settings,
                image.exposure_hint,
                [0.0, 0.0],
            ));
        }
        let mut trained = Vec::new();
        for (index, settings) in library.iter().enumerate() {
            let image = &dataset.images[index];
            trained.extend(prediction_error(
                &result.look,
                &model,
                image,
                settings,
                image.exposure_hint,
                [0.0, 0.0],
            ));
        }
        eprintln!(
            "max_sweeps {max_sweeps}: held {:.3} train {:.3} converged {} evaluations {} lambda grl {:.2} resp {:.1}",
            median(held),
            median(trained),
            result.diagnostics.converged,
            result.diagnostics.evaluations,
            result.lambdas.grl,
            result.lambdas.response_tone,
        );
    }
    for response in [1.0_f64, 10.0, 100.0] {
        let fit_options = FitOptions {
            max_sweeps: 8,
            run_gcv: false,
            initial_lambdas: looklab_fit::StageLambdas {
                tone: 0.1,
                tint: 2.87,
                grl: 11.4,
                response_tone: response,
                response_tint: response,
                response_chroma: response,
                response_hue: response,
                response_lightness: response,
                response_wb: response,
                ..looklab_fit::StageLambdas::default()
            },
            ..options()
        };
        let result = fit_controlled(train, &dataset.schema, 1, &sim(), &fit_options).expect("fit");
        let model = result
            .control_response
            .as_ref()
            .expect("model")
            .model
            .clone();
        let mut held = Vec::new();
        for (index, settings) in held_out.iter().enumerate() {
            let image = &dataset.images[library.len() + index];
            held.extend(prediction_error(
                &result.look,
                &model,
                image,
                settings,
                image.exposure_hint,
                [0.0, 0.0],
            ));
        }
        let mut trained = Vec::new();
        for (index, settings) in library.iter().enumerate() {
            let image = &dataset.images[index];
            trained.extend(prediction_error(
                &result.look,
                &model,
                image,
                settings,
                image.exposure_hint,
                [0.0, 0.0],
            ));
        }
        eprintln!(
            "response lambda {response}: held {:.3} train {:.3}",
            median(held),
            median(trained)
        );
    }
}

#[cfg(feature = "long-tests")]
#[test]
fn predicts_held_out_rerenders_at_unseen_settings() {
    let mut config = config();
    config.base.hint_sd = 0.0;
    config.base.wb_sd = 0.0;
    let held_out = group_settings();
    let library = library_settings();
    let dataset = controlled_dataset(&config);
    let train = &dataset.images[..library.len()];
    let started = std::time::Instant::now();
    let fit_options = FitOptions {
        max_sweeps: FitOptions::default().max_sweeps,
        ..options()
    };
    let result = estimate_controlled(train, &dataset.schema, 1, &sim(), &fit_options)
        .expect("controlled estimate");
    let elapsed = started.elapsed();
    let exposure_mean = result
        .images
        .iter()
        .zip(train)
        .map(|(nuisance, image)| nuisance.exposure - image.exposure_hint)
        .sum::<f64>()
        / train.len() as f64;
    assert!(
        exposure_mean.abs() < 1e-9,
        "native exposure mean {exposure_mean}"
    );
    let mut look = result.look;
    look.clip.k = result.realization.clip_k;
    let model = &result
        .control_response
        .as_ref()
        .expect("control model")
        .model;
    let mut errors = Vec::new();
    let mut truth_errors = Vec::new();
    for (index, settings) in held_out.iter().enumerate() {
        let image = &dataset.images[library.len() + index];
        errors.extend(prediction_error(
            &look,
            model,
            image,
            settings,
            image.exposure_hint,
            [0.0, 0.0],
        ));
        let fitted = realize(&look, Some(model), settings, ExposureInput::CapturedRaw).unwrap();
        let truth = realize(
            &dataset.truth_look,
            Some(&dataset.truth_model),
            settings,
            ExposureInput::CapturedRaw,
        )
        .unwrap();
        for rgb in image.samples.in_rgb() {
            let [fitted, truth] = [&fitted, &truth].map(|realization| {
                let scale = libm::pow(2.0, image.exposure_hint + realization.exposure_ev);
                let cam = core::array::from_fn(|channel| {
                    f64::from(rgb[channel]) * realization.wb_gain[channel] * scale
                });
                let xyz = looklab_color::Xyz::from_array(image.transform.mul_vec(cam));
                output_encode_clip(
                    realization.look.eval(xyz),
                    config.base.space,
                    realization.look.clip.k,
                )
            });
            truth_errors.push(looklab_color::ucs::delta_e_ucs(fitted, truth));
        }
    }
    let mut train_errors = Vec::new();
    for (index, settings) in library.iter().enumerate() {
        let image = &dataset.images[index];
        train_errors.extend(prediction_error(
            &look,
            model,
            image,
            settings,
            image.exposure_hint,
            [0.0, 0.0],
        ));
    }
    errors.sort_by(f64::total_cmp);
    let held_median = errors[errors.len() / 2];
    println!(
        "held-out rerenders: n {} median {:.3} p95 {:.3} RMS {:.3}; train median {:.3}; converged {}; lambdas {:?}; fit {:?}",
        errors.len(),
        held_median,
        errors[errors.len() * 95 / 100],
        (errors.iter().map(|error| error * error).sum::<f64>() / errors.len() as f64).sqrt(),
        median(train_errors),
        result.diagnostics.converged,
        result.lambdas,
        elapsed
    );
    truth_errors.sort_by(f64::total_cmp);
    println!(
        "held-out versus truth: n {} median {:.3} p95 {:.3} RMS {:.3}",
        truth_errors.len(),
        truth_errors[truth_errors.len() / 2],
        truth_errors[truth_errors.len() * 95 / 100],
        (truth_errors.iter().map(|error| error * error).sum::<f64>() / truth_errors.len() as f64)
            .sqrt()
    );
    let mut probe_errors = Vec::new();
    let mut weighted_error = 0.0;
    let mut weight = 0.0;
    for probe in looklab_model::probes::v1().probes {
        let fitted = output_encode_clip(look.eval(probe.xyz), config.base.space, look.clip.k);
        let truth = output_encode_clip(
            dataset.truth_look.eval(probe.xyz),
            config.base.space,
            dataset.clip_k,
        );
        let error = looklab_color::ucs::delta_e_ucs(fitted, truth);
        probe_errors.push(error);
        weighted_error += probe.weight * error * error;
        weight += probe.weight;
    }
    probe_errors.sort_by(f64::total_cmp);
    println!(
        "published probes: n {} median {:.3} p95 {:.3} weighted RMS {:.3}",
        probe_errors.len(),
        probe_errors[probe_errors.len() / 2],
        probe_errors[probe_errors.len() * 95 / 100],
        (weighted_error / weight).sqrt()
    );
    assert!(
        result
            .diagnostics
            .stationarity
            .is_some_and(|report| report.certificate.is_certified_stationary()),
        "controlled estimate did not certify: {:?}",
        result.diagnostics.stationarity
    );
    assert!(held_median <= 1.5);
}

#[cfg(feature = "long-tests")]
#[test]
fn hue_localized_blue_response_is_predicted() {
    use looklab_model::realization::GRL_FEATURES;

    let config = config();
    let truth = localized_hue_model(&config.schema, 1, &sim(), GRL_FEATURES - 2, 0.12);
    let dataset = controlled_dataset_with(&config, truth);
    let library = library_settings();
    let production = FitOptions {
        max_sweeps: FitOptions::default().max_sweeps,
        ..options()
    };
    let result = estimate_controlled(
        &dataset.images[..library.len()],
        &dataset.schema,
        1,
        &sim(),
        &production,
    )
    .expect("localized fit");
    assert_main_certified(&result);
    let model = result
        .control_response
        .as_ref()
        .expect("model")
        .model
        .clone();
    let mut errors = Vec::new();
    for (index, settings) in group_settings().iter().enumerate() {
        let image = &dataset.images[library.len() + index];
        errors.extend(prediction_error(
            &result.look,
            &model,
            image,
            settings,
            image.exposure_hint,
            [0.0, 0.0],
        ));
    }
    let error_median = median(errors);
    println!("hue-localized blue median {error_median:.3}");
    assert!(error_median <= 4.0);
}

#[test]
fn refit_recovers_responses_with_theta_fixed() {
    use looklab_model::realization::{ControlResponseModel, LayerKind};

    let settings = [0, 0, 2, 4, 2, 4, 4]
        .into_iter()
        .map(|value| {
            let mut settings = Settings::new();
            if value != 0 {
                step("color", value, &mut settings);
            }
            settings
        })
        .collect();
    let config = ControlSynthConfig {
        base: SynthConfig {
            seed: 0x2211,
            samples_per_image: 120,
            noise_ucs: 0.15,
            exposure_sd: 0.0,
            hint_sd: 0.0,
            wb_sd: 0.0,
            ..SynthConfig::default()
        },
        schema: schema(),
        epoch: 1,
        base_sim: sim(),
        settings,
        groups: Vec::new(),
        response_scale: 0.22,
        truth_seed: 0x3311,
    };
    let initial = ControlResponseModel::zeroed(&config.schema, config.epoch, &config.base_sim, 1)
        .expect("zero model");
    let mut truth = initial.clone();
    let color = truth
        .controls
        .iter_mut()
        .find(|control| control.key == key("color"))
        .expect("color control");
    for response in &mut color.values {
        if let ControlValue::Step(value) = response.value {
            response
                .delta
                .add(LayerKind::Chroma, 0, value as f64 * config.response_scale);
        }
    }
    let dataset = controlled_dataset_with(&config, truth);
    let (held, training) = dataset.images.split_last().expect("held image");
    let result = looklab_fit::refit_responses(
        &dataset.truth_look,
        training,
        &dataset.schema,
        config.epoch,
        &config.base_sim,
        &initial,
        &options(),
    )
    .expect("response refit");
    let error = |model| {
        median(prediction_error(
            &dataset.truth_look,
            model,
            held,
            &held.settings,
            held.exposure_hint,
            [0.0, 0.0],
        ))
    };
    let fitted = error(&result.model);
    let baseline = error(&initial);
    assert!(
        fitted < 1.0 && fitted < 0.5 * baseline,
        "held-out median ΔE: fitted {fitted}, no response {baseline}"
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn non_default_images_reduce_theta_uncertainty() {
    let dataset = controlled_dataset(&config());
    let library = library_settings();
    let defaults = &dataset.images[..6];
    let with_non_default = &dataset.images[..library.len()];
    let production = FitOptions {
        max_sweeps: FitOptions::default().max_sweeps,
        ..options()
    };
    let base =
        fit_controlled(defaults, &dataset.schema, 1, &sim(), &production).expect("default fit");
    let extended = fit_controlled(with_non_default, &dataset.schema, 1, &sim(), &production)
        .expect("joint fit");
    assert!(base.diagnostics.converged, "default fit did not converge");
    assert!(extended.diagnostics.converged, "joint fit did not converge");
    let base_trace = trace(&base.probes);
    let extended_trace = trace(&extended.probes);
    println!("theta probe covariance trace: {base_trace:.4} -> {extended_trace:.4}");
    assert!(
        extended_trace < 0.9 * base_trace,
        "trace {base_trace} -> {extended_trace}"
    );
}

#[cfg(feature = "long-tests")]
#[test]
fn recipe_images_do_not_move_theta() {
    use looklab_model::realization::{ControlResponseModel, LayerKind};
    let mut config = config();
    config.schema = validate_control_schema(
        r#"
body: fujifilm/x-t5
epochs:
  - id: 1
    firmware: { from: "1.00", to: "1.99" }
    native_sims:
      - key: classic_chrome
        look: classic-chrome
        makernote: { tag: FilmMode, value: 0x0600 }
    exposure_modes:
      - key: dr100
      - key: dr200
    controls:
      - key: dynamic_range
        type: enum
        values: [dr100, dr200]
        default: dr100
        look_affecting: true
        affects: [tone, exposure]
        constraints: { min_iso: { dr200: 320 } }
        makernote: { tag: DevelopmentDynamicRange, values: { dr100: 100, dr200: 200 } }
      - key: color
        type: int
        range: [0, 1]
        step: 1
        default: 0
        look_affecting: true
        affects: [chroma]
        makernote: { tag: Saturation, values: { 0: 0, 1: 0xe0 } }
    solve_plan:
      - stage: tone
        controls: [dynamic_range]
      - stage: color
        controls: [color]
"#,
    )
    .expect("minimal recipe schema");
    config.base.samples_per_image = 48;
    config.base.noise_ucs = 0.4;
    config.base.hint_sd = 0.0;
    config.base.wb_sd = 0.0;
    let mut dr = Settings::new();
    name("dynamic_range", "dr200", &mut dr);
    config.settings = vec![Settings::new(); 3];
    config.settings.extend([dr.clone(), dr.clone()]);
    let native_count = config.settings.len();
    config.settings.push(dr.clone());
    step("color", 1, &mut dr);
    config.settings.push(dr);
    config.groups = vec![None; native_count];
    config.groups.extend([Some([7; 16]); 2]);
    let mut truth = ControlResponseModel::zeroed(&config.schema, 1, &sim(), 1).unwrap();
    truth.exposure.modes[1].ev = 0.35;
    let color = truth
        .controls
        .iter_mut()
        .find(|control| control.key == key("color"))
        .unwrap();
    let value = color
        .values
        .iter_mut()
        .find(|value| value.value == ControlValue::Step(1))
        .unwrap();
    value.delta.add(LayerKind::Chroma, 0, 1.2);
    let native = controlled_dataset_with(&config, truth);
    let recipe_count = config.settings.len() - native_count;
    let mut recipe_images: Vec<FitImage> = native.images[native_count..].to_vec();
    for image in &mut recipe_images {
        image.intent = ImageIntent::Recipe;
        image.exposure_hint += 0.35;
    }
    let mut all = native.images[..native_count].to_vec();
    all.extend(recipe_images);
    let production = FitOptions {
        max_sweeps: FitOptions::default().max_sweeps,
        identity_scale: 4.0,
        run_gcv: false,
        initial_lambdas: looklab_fit::StageLambdas {
            tone: 1.0,
            tint: 1.0,
            grl: 1.0,
            response_tone: 1.0,
            response_chroma: 1.0,
            ..Default::default()
        },
        ..options()
    };
    let without = estimate_controlled(
        &native.images[..native_count],
        &native.schema,
        1,
        &sim(),
        &production,
    )
    .expect("native fit");
    let with =
        estimate_controlled(&all, &native.schema, 1, &sim(), &production).expect("recipe fit");
    assert_main_certified(&without);
    assert_main_certified(&with);
    assert!(without.diagnostics.recipe_stationarity.is_none());
    let recipe = with
        .diagnostics
        .recipe_stationarity
        .expect("separate recipe certificate");
    assert_eq!(recipe.origin, looklab_fit::CertificateOrigin::RecipeStage);
    assert!(
        recipe.certificate.is_certified_stationary(),
        "recipe certificate: {recipe:?}"
    );
    assert_eq!(without.look.clip.k.to_bits(), with.look.clip.k.to_bits());
    let native_sum = |fit: &looklab_fit::FitResult| {
        fit.images[..native_count]
            .iter()
            .map(|image| image.exposure)
            .sum::<f64>()
    };
    assert!((native_sum(&with) - native_sum(&without)).abs() < 1e-10);
    let recipe_mean = with.images[native_count..]
        .iter()
        .zip(&all[native_count..])
        .map(|(fit, image)| fit.exposure - image.exposure_hint)
        .sum::<f64>()
        / recipe_count as f64;
    assert!(
        recipe_mean < -0.1,
        "recipe exposure displacement {recipe_mean}"
    );
    assert_eq!(
        without.realization.exposure_offsets.len(),
        with.realization.exposure_offsets.len()
    );
    for (left, right) in without
        .realization
        .exposure_offsets
        .iter()
        .zip(&with.realization.exposure_offsets)
    {
        assert_eq!(left.mode, right.mode);
        assert_eq!(left.offset.to_bits(), right.offset.to_bits());
    }
    let native_model = &without.control_response.as_ref().unwrap().model;
    let recipe_model = &with.control_response.as_ref().unwrap().model;
    assert!(
        without
            .realization
            .exposure_offsets
            .iter()
            .any(|offset| offset.offset.abs() > 0.01)
    );
    for offset in &without.realization.exposure_offsets {
        let index = offset.mode.0 as usize;
        assert_eq!(
            native_model.exposure.modes[index].ev.to_bits(),
            recipe_model.exposure.modes[index].ev.to_bits(),
            "recipe CRM changed calibrated mode {:?}",
            offset.mode
        );
    }
    let index = all.len() - 1;
    let image = &all[index];
    let nuisance = with.images[index];
    let mut look = with.look.clone();
    look.clip.k = with.realization.clip_k;
    let error = |model| {
        median(prediction_error(
            &look,
            model,
            image,
            &image.settings,
            nuisance.exposure,
            [nuisance.wb_log_r, nuisance.wb_log_b],
        ))
    };
    let baseline = error(native_model);
    let fitted = error(recipe_model);
    assert!(
        baseline > 1.0 && fitted < 0.8 * baseline,
        "recipe response median ΔE {baseline} -> {fitted}"
    );
    println!("recipe response median ΔE {baseline:.6} -> {fitted:.6}");
    println!("recipe certificate: {recipe:?}");
    println!("recipe images: {recipe_count}");
    assert!(
        without
            .look
            .coef_vector()
            .iter()
            .zip(with.look.coef_vector().iter())
            .all(|(left, right)| left.to_bits() == right.to_bits())
    );
}

#[test]
fn rerender_groups_share_input_pixels_and_support_inflates() {
    let dataset = controlled_dataset(&config());
    let library = library_settings().len();
    let group: Vec<&FitImage> = dataset.images[library..].iter().collect();
    let reference = group[0].samples.in_rgb();
    for image in &group[1..] {
        assert_eq!(reference, image.samples.in_rgb());
    }
    let model = random_control_model(&dataset.schema, 1, &sim(), 9, 0.05);
    let mut observed = Settings::new();
    step("color", 2, &mut observed);
    let mut far = Settings::new();
    step("color", 4, &mut far);
    let support = looklab_model::realization::Support {
        controls: vec![looklab_model::realization::ControlSupport {
            key: key("color"),
            default: ControlValue::Step(0),
            observed: vec![ControlValue::Step(0), ControlValue::Step(2)],
            evidence: Vec::new(),
        }],
    };
    assert_eq!(support.inflation(&observed), 1.0);
    assert!(support.inflation(&far) > 1.0);
    let _ = model;
}

#[cfg(feature = "long-tests")]
#[test]
fn free_exposure_modes_own_the_mean_under_each_prior() {
    let mut images = looklab_fit::synth::dataset(&SynthConfig {
        images: 6,
        samples_per_image: 48,
        hint_sd: 0.0,
        ..SynthConfig::default()
    })
    .images;
    for (index, image) in images.iter_mut().enumerate() {
        let mode = (index / 2) as u32;
        image.exposure_mode = looklab_fit::ExposureModeId(mode);
        image.exposure_hint -= 0.4 * f64::from(mode);
    }
    let train = &images;
    let tight = FitOptions {
        exposure_mode_prior_sd: 0.01,
        max_sweeps: 4,
        run_gcv: false,
        ..options()
    };
    let loose = FitOptions {
        exposure_mode_prior_sd: 3.0,
        ..tight
    };
    let tight_fit = looklab_fit::fit(train, &tight).expect("tight mode fit");
    let loose_fit = looklab_fit::fit(train, &loose).expect("loose mode fit");
    for fit in [&tight_fit, &loose_fit] {
        let mut by_mode = std::collections::BTreeMap::<_, (f64, usize)>::new();
        for (image, nuisance) in train.iter().zip(&fit.images) {
            let (sum, count) = by_mode.entry(image.exposure_mode).or_default();
            *sum += nuisance.exposure - image.exposure_hint;
            *count += 1;
        }
        assert!(
            by_mode.len() >= 3,
            "fixture must carry two free exposure modes"
        );
        for (mode, (sum, count)) in by_mode {
            let mean = sum / count as f64;
            assert!(mean.abs() < 1e-9, "mode {mode:?} mean offset {mean}");
        }
    }

    let largest_mode = |fit: &looklab_fit::FitResult| {
        fit.realization
            .exposure_offsets
            .iter()
            .map(|entry| entry.offset.abs())
            .fold(0.0, f64::max)
    };
    assert!(largest_mode(&loose_fit) > 0.001);
    assert!(largest_mode(&tight_fit) < largest_mode(&loose_fit));
    println!(
        "largest free mode offset: tight {:.9} loose {:.9}",
        largest_mode(&tight_fit),
        largest_mode(&loose_fit)
    );
}

fn mark_rerender(image: &mut FitImage, group: [u8; 16]) {
    let samples = &image.samples;
    let mut header = samples.header().clone();
    header.rerender_group = Some(looklab_samples::RerenderGroupId::new(group));
    image.samples = looklab_samples::SampleSet::new(
        header,
        samples.in_rgb().to_vec(),
        samples.out_rgb().to_vec(),
        samples.density_w().to_vec(),
        samples.flags().to_vec(),
    )
    .expect("same RAW samples")
    .into();
}

#[test]
fn rerenders_anchor_the_exposure_mean_once_per_raw() {
    let mut images = looklab_fit::synth::dataset(&SynthConfig {
        images: 2,
        samples_per_image: 64,
        hint_sd: 0.0,
        ..SynthConfig::default()
    })
    .images;
    images[0].exposure_hint += 0.4;
    images[1].exposure_hint -= 0.4;
    mark_rerender(&mut images[0], [1; 16]);
    images.push(images[0].clone());
    let fitted = looklab_fit::fit(
        &images,
        &FitOptions {
            max_sweeps: 4,
            run_gcv: false,
            ..options()
        },
    )
    .expect("fit");
    let shifts: Vec<_> = fitted
        .images
        .iter()
        .zip(&images)
        .map(|(nuisance, image)| nuisance.exposure - image.exposure_hint)
        .collect();
    assert!(
        (0.5 * (shifts[0] + shifts[2]) + shifts[1]).abs() < 1e-9,
        "{shifts:?}"
    );
    assert!(shifts.iter().sum::<f64>().abs() > 1e-3, "{shifts:?}");
}

#[cfg(feature = "long-tests")]
#[test]
fn capped_hessian_rows_converge_on_a_noisy_fit() {
    let dataset = controlled_dataset(&config());
    let library = library_settings();
    let train = &dataset.images[..library.len()];
    let capped = FitOptions {
        hessian_samples: 997,
        max_sweeps: FitOptions::default().max_sweeps,
        ..options()
    };
    let result =
        estimate_controlled(train, &dataset.schema, 1, &sim(), &capped).expect("capped-row fit");
    assert_main_certified(&result);
    assert_eq!(result.diagnostics.hessian_samples, capped.hessian_samples);
    assert_eq!(
        result.diagnostics.operator_rows, result.diagnostics.objective_samples,
        "final-stage curvature operator did not use the full active row set"
    );
    assert!(
        result.diagnostics.converged,
        "capped noisy fit did not converge after {} evaluations",
        result.diagnostics.evaluations
    );
    let lambdas = result.lambdas;
    for value in [
        lambdas.tone,
        lambdas.tint,
        lambdas.grl,
        lambdas.residual,
        lambdas.response_tone,
        lambdas.response_tint,
        lambdas.response_chroma,
        lambdas.response_hue,
        lambdas.response_lightness,
        lambdas.response_wb,
    ] {
        assert!(value.is_finite() && value >= 0.0, "lambda {value}");
    }
    assert!(result.realization.clip_k.is_finite());
    for image in &result.images {
        assert!(image.exposure.is_finite());
        assert!(image.wb_log_r.is_finite());
        assert!(image.wb_log_b.is_finite());
    }
    let mut look = result.look;
    look.clip.k = result.realization.clip_k;
    let model = &result
        .control_response
        .as_ref()
        .expect("control model")
        .model;
    let mut errors = Vec::new();
    for ((image, settings), nuisance) in train.iter().zip(&library).zip(&result.images) {
        errors.extend(prediction_error(
            &look,
            model,
            image,
            settings,
            nuisance.exposure,
            [nuisance.wb_log_r, nuisance.wb_log_b],
        ));
    }
    assert!(median(errors) <= 2.5);
}

#[test]
fn an_exhausted_budget_never_reports_convergence() {
    let dataset = controlled_dataset(&config());
    let library = library_settings();
    let train = &dataset.images[..library.len()];
    let exhausted = FitOptions {
        sweep_budget: 0.0,
        ..options()
    };
    let result =
        fit_controlled(train, &dataset.schema, 1, &sim(), &exhausted).expect("budget-limited fit");
    assert!(
        !result.diagnostics.converged,
        "a fit that spent its whole budget certified stationarity after {} evaluations",
        result.diagnostics.evaluations
    );
    assert!(result.diagnostics.recipe_stationarity.is_none());
    let mut with_recipe = train.to_vec();
    let mut recipe = dataset.images[library.len()].clone();
    recipe.intent = ImageIntent::Recipe;
    with_recipe.push(recipe);
    let with = estimate_controlled(&with_recipe, &dataset.schema, 1, &sim(), &exhausted)
        .expect("budget-limited native fit with recipes");
    assert_eq!(
        with.diagnostics.recipe_stationarity.unwrap().certificate,
        looklab_fit::StationarityCertificate::Unresolved {
            termination: looklab_fit::CertificateTermination::NativeEndpointUncertified,
        }
    );
}

#[test]
fn resumed_controlled_fit_keeps_checkpoint_theta() {
    let dataset = controlled_dataset(&config());
    let library = library_settings();
    let train = &dataset.images[..library.len()];
    let first_options = FitOptions {
        max_sweeps: 1,
        ..options()
    };
    let (first, mut state) = looklab_fit::fit_controlled_with_history_resumable(
        train,
        &dataset.schema,
        1,
        &sim(),
        &first_options,
        None,
        None,
    )
    .expect("first attempt");
    assert!(!first.diagnostics.converged);
    let terminal = state.take().expect("non-converged state");
    let revised = FitOptions {
        seed: first_options.seed ^ 0x1234,
        sweep_budget: 0.0,
        ..options()
    };
    let (resumed, _) = looklab_fit::fit_controlled_with_history_resumable(
        train,
        &dataset.schema,
        1,
        &sim(),
        &revised,
        None,
        Some(&terminal),
    )
    .expect("resume");
    assert!(
        first
            .look
            .coef_vector()
            .iter()
            .zip(resumed.look.coef_vector().iter())
            .all(|(before, after)| before.to_bits() == after.to_bits()),
        "resume ran fresh initialization over the restored checkpoint"
    );
}

#[test]
fn random_settings_round_trip_through_realize() {
    let schema = schema();
    let model = random_control_model(&schema, 1, &sim(), 3, 0.05);
    let mut rng = rand_chacha::ChaCha12Rng::seed_from_u64(11);
    for _ in 0..8 {
        let settings = random_settings(&model, &mut rng, 0.5);
        let realization = realize(
            &looklab_model::Look::colorimetric_spline().expect("spline"),
            Some(&model),
            &settings,
            ExposureInput::Scene(&model.exposure.steps),
        )
        .expect("realizes");
        assert!(realization.wb_gain.iter().all(|value| value.is_finite()));
        assert!(realization.exposure_ev.is_finite());
    }
}
