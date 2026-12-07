// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use crate::hierarchical::{
    NativeStageMemo, fit_hierarchical_from_native_stage, native_stage_digest,
};
use crate::types::ContributorId;

#[test]
fn recipe_stage_memo_matches_cold_fit() {
    prove_native_stage_reuse(false);
}

#[test]
fn control_response_recipe_stage_memo_matches_cold_fit() {
    prove_native_stage_reuse(true);
}

fn options() -> HierOptions {
    HierOptions {
        fit: FitOptions {
            max_sweeps: 1,
            sweep_budget: f64::INFINITY,
            run_gcv: false,
            fit_residual: false,
            ..FitOptions::default()
        },
        outer_iterations: 1,
        body_iterations: 1,
        threads: FitThreads::SERIAL,
        ..HierOptions::default()
    }
}

fn recipe_fixture(controlled: bool) -> HierInput {
    let mut input = fixture(controlled);
    input.bodies.truncate(1);
    let target = &input.bodies[0].realizations[0].target;
    input.families.retain(|family| &family.target == target);
    let native = &mut input.bodies[0].realizations[0].images[0].image;
    native.stage_weights.native_body = Some(ImageWeights {
        trust_weight: native.trust_weight,
        sample_trust: native.sample_trust.clone(),
        duplicates: 0,
    });
    if !controlled {
        let images = &mut input.bodies[0].realizations[0].images;
        let mut recipe = images[0].clone();
        recipe.image.intent = ImageIntent::Recipe;
        images.push(recipe);
    }
    input
}

fn cbor(value: &impl Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).unwrap();
    bytes
}

#[expect(clippy::disallowed_types, reason = "native-stage fixture timings")]
fn prove_native_stage_reuse(controlled: bool) {
    let original = recipe_fixture(controlled);
    let mut options = options();
    let original_fit = fit_hierarchical(&original, &options).unwrap();
    let bytes = original_fit.native_stage.as_ref().unwrap().to_bytes();
    let mut unsupported = bytes.clone();
    unsupported[0] = unsupported[0].wrapping_add(1);
    assert!(matches!(
        NativeStageMemo::from_bytes(&unsupported),
        Err(FitError::NativeStageMemo(_))
    ));
    assert!(NativeStageMemo::from_bytes(&bytes[..bytes.len() - 1]).is_err());
    let decode_start = Instant::now();
    let memo = NativeStageMemo::from_bytes(&bytes).unwrap();
    let decode_time = decode_start.elapsed();
    assert_eq!(memo.to_bytes(), bytes);

    let mut changed = original.clone();
    let images = &mut changed.bodies[0].realizations[0].images;
    let mut recipe = images.pop().unwrap();
    assert_eq!(recipe.image.intent, ImageIntent::Recipe);
    recipe.image.trust_weight = 0.875;
    recipe.image.contributor = ContributorId(1_000);
    if controlled {
        recipe
            .image
            .settings
            .set(ControlKey::new("color").unwrap(), ControlValue::Step(-2));
    }
    images.insert(0, recipe.clone());
    images.push(recipe);
    let native = &mut images[1].image;
    native.trust_weight = 0.95;
    native.sample_trust = Some(vec![0.875; native.samples.n()].into());
    native.stage_weights.published_body = Some(ImageWeights {
        trust_weight: native.trust_weight,
        sample_trust: native.sample_trust.clone(),
        duplicates: 0,
    });

    let native_identity = native_stage_digest(&original, &options);
    options.gauges.clone_from(&original_fit.components);
    let mut serial = None;
    for threads in [1, 4] {
        options.threads = FitThreads::new(NonZeroUsize::new(threads).unwrap());
        assert_eq!(native_stage_digest(&changed, &options), native_identity);
        let cold_start = Instant::now();
        let cold = fit_hierarchical(&changed, &options).unwrap();
        let cold_time = cold_start.elapsed();
        let hot_start = Instant::now();
        let hot = fit_hierarchical_from_native_stage(&changed, &options, &memo).unwrap();
        let hot_time = hot_start.elapsed();
        for (name, expected, actual) in [
            ("families", cbor(&cold.families), cbor(&hot.families)),
            ("bodies", cbor(&cold.bodies), cbor(&hot.bodies)),
            (
                "realizations",
                cbor(&cold.realizations),
                cbor(&hot.realizations),
            ),
            ("components", cbor(&cold.components), cbor(&hot.components)),
            (
                "diagnostics",
                cbor(&cold.diagnostics),
                cbor(&hot.diagnostics),
            ),
            ("state", cbor(&cold.state), cbor(&hot.state)),
        ] {
            assert!(expected == actual, "{name} differs at {threads} threads");
        }
        let cold_bytes = cbor(&cold);
        assert!(cold_bytes == cbor(&hot));
        assert_ne!(cold.state.fingerprint, original_fit.state.fingerprint);
        assert!(
            cold.realizations
                .iter()
                .any(|realization| realization.recipe_fitted)
        );
        assert!(cold.native_stage.unwrap().to_bytes() == bytes);
        assert!(hot.native_stage.unwrap().to_bytes() == bytes);
        if let Some(serial) = &serial {
            assert!(&cold_bytes == serial);
        } else {
            serial = Some(cold_bytes);
        }
        println!(
            "native-stage controlled={controlled} threads={threads} bytes={} decode_ms={:.3} R1_ms={:.3} R2_ms={:.3}",
            bytes.len(),
            decode_time.as_secs_f64() * 1e3,
            cold_time.as_secs_f64() * 1e3,
            hot_time.as_secs_f64() * 1e3,
        );
    }
    changed.bodies[0].realizations[0].images[1]
        .image
        .exposure_hint = 0.0;
    assert!(matches!(
        fit_hierarchical_from_native_stage(&changed, &options, &memo),
        Err(FitError::NativeStageMismatch)
    ));
}

#[test]
fn recipe_only_control_response_does_not_change_native_identity() {
    let recipe = recipe_fixture(true);
    let mut native = recipe.clone();
    let realization = &mut native.bodies[0].realizations[0];
    realization
        .images
        .retain(|tag| tag.image.intent == ImageIntent::Native);
    realization.model = None;
    assert_eq!(
        native_stage_digest(&native, &options()),
        native_stage_digest(&recipe, &options())
    );
}

#[test]
fn native_identity_binds_reserved_capture_evidence() {
    let input = recipe_fixture(false);
    let mut options = options();
    let realization = &input.bodies[0].realizations[0];
    let no_reserved = native_stage_digest(&input, &options);
    options
        .reserved_holdouts
        .push(crate::hierarchical::ReservedRealization {
            realization: realization.id.clone(),
            units: Default::default(),
            images: vec![realization.images[0].clone()],
        });
    let reserved = native_stage_digest(&input, &options);
    assert_ne!(no_reserved, reserved);
    options.reserved_holdouts[0].images[0].image.holdout_group =
        Some(crate::HoldoutGroupId::new([1; 32]));
    assert_ne!(native_stage_digest(&input, &options), reserved);
}

#[test]
fn native_stage_digest_covers_solver_inputs() {
    let input = recipe_fixture(false);
    let options = options();
    let identity = native_stage_digest(&input, &options);
    let mut sample_changed = input.clone();
    let image = &mut sample_changed.bodies[0].realizations[0].images[0].image;
    let samples = &image.samples;
    let mut outputs = samples.out_rgb().to_vec();
    outputs[0][0] *= 0.5;
    image.samples = looklab_samples::SampleSet::new(
        samples.header().clone(),
        samples.in_rgb().to_vec(),
        outputs,
        samples.density_w().to_vec(),
        samples.flags().to_vec(),
    )
    .unwrap()
    .into();
    assert_ne!(native_stage_digest(&sample_changed, &options), identity);

    let mut weight_changed = input.clone();
    let image = &mut weight_changed.bodies[0].realizations[0].images[0].image;
    image
        .stage_weights
        .native_look
        .as_mut()
        .unwrap()
        .sample_trust = Some(vec![0.8; image.samples.n()].into());
    assert_ne!(native_stage_digest(&weight_changed, &options), identity);

    let mut fallback = input.clone();
    fallback.bodies[0].realizations[0].images[0]
        .image
        .stage_weights
        .native_body = None;
    assert_eq!(native_stage_digest(&fallback, &options), identity);
    fallback.bodies[0].realizations[0].images[0]
        .image
        .trust_weight = 0.95;
    assert_ne!(native_stage_digest(&fallback, &options), identity);

    let fit = fit_hierarchical(&input, &options).unwrap();
    let mut gauged = options.clone();
    gauged.gauges = fit.components.clone();
    assert_eq!(native_stage_digest(&input, &gauged), identity);
    gauged.gauges[0].exposure_mode.0 += 1;
    assert_ne!(native_stage_digest(&input, &gauged), identity);

    let mut pinned = options.clone();
    pinned.body_pin = BodyPin::Native(fit.state.bodies.clone());
    assert_ne!(native_stage_digest(&input, &pinned), identity);
    let mut prior = options.clone();
    prior.fit.exposure_prior_sd *= 2.0;
    assert_ne!(native_stage_digest(&input, &prior), identity);
    let mut seed = options.clone();
    seed.fit.seed ^= 1;
    assert_ne!(native_stage_digest(&input, &seed), identity);
    let mut resume = options.clone();
    resume.resume = Some(fit.state);
    assert_ne!(native_stage_digest(&input, &resume), identity);

    let mut support = input.clone();
    support.families[0].previous_support = Some(crate::types::PreviousSupport {
        uncertainty_method: Default::default(),
        calibration_covariance: Default::default(),
        fit_covariance: Default::default(),
        sigma: vec![true],
        bias: vec![false],
    });
    assert_ne!(native_stage_digest(&support, &options), identity);
}
