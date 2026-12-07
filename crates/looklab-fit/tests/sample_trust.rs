// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-sample trust weights reach the likelihood (docs/05 §6 region caps).

#![cfg(feature = "synth")]
#![allow(clippy::disallowed_types)]
// The long recovery cases are compiled only for the pre-release tier.
#![cfg_attr(not(feature = "long-tests"), allow(dead_code, unused_imports))]

use looklab_fit::synth::{self, LookSelector, SynthConfig};
use looklab_fit::{FitImage, FitOptions, fit};

fn pool(seed: u64, images: usize) -> Vec<FitImage> {
    let config = SynthConfig {
        seed,
        images,
        samples_per_image: 500,
        noise_ucs: 0.6,
        ..SynthConfig::default()
    };
    let truth = synth::truth_look(seed);
    synth::dataset_with(&config, &truth, &LookSelector::Single(&truth)).images
}

#[cfg(feature = "long-tests")]
#[test]
fn zero_sample_trust_removes_an_image_from_the_likelihood() {
    let options = FitOptions {
        seed: 3,
        ..FitOptions::default()
    };
    let mut images = pool(21, 3);
    let hint = images[2].exposure_hint;
    let n = images[2].samples.n();
    images[2].sample_trust = Some(vec![0.0; n].into());
    let fitted = fit(&images, &options).expect("muted");

    // The exposure gauge owns the mean of captures with positive likelihood mass.
    assert!(
        (fitted.images[2].exposure - hint).abs() < 1e-9,
        "muted image moved its exposure from {hint} to {}",
        fitted.images[2].exposure
    );
    let moved = fitted
        .images
        .iter()
        .take(2)
        .zip(images.iter().take(2))
        .map(|(fitted, image)| (fitted.exposure - image.exposure_hint).abs())
        .fold(0.0_f64, f64::max);
    assert!(moved > 1e-3, "the weighted images did not move at all");
    let mean = fitted
        .images
        .iter()
        .take(2)
        .zip(images.iter())
        .map(|(fit, image)| fit.exposure - image.exposure_hint)
        .sum::<f64>()
        / 2.0;
    assert!(mean.abs() < 1e-9, "active capture mean {mean}");
    let without = fit(&images[..2], &options).expect("without muted image");
    for (actual, expected) in fitted.images.iter().zip(&without.images) {
        for delta in [
            actual.exposure - expected.exposure,
            actual.wb_log_r - expected.wb_log_r,
            actual.wb_log_b - expected.wb_log_b,
        ] {
            assert!(delta.abs() < 1e-3, "active nuisance changed by {delta}");
        }
    }
    let max_error = looklab_model::probes::v1()
        .probes
        .iter()
        .map(|probe| {
            looklab_color::ucs::delta_e_ucs(
                fitted.look.eval(probe.xyz),
                without.look.eval(probe.xyz),
            )
        })
        .fold(0.0_f64, f64::max);
    assert!(
        max_error < 1e-2,
        "muted image changed the Look by {max_error} ΔE"
    );
}

#[test]
fn sample_trust_must_match_the_sample_count() {
    let mut images = pool(22, 2);
    images[0].sample_trust = Some([1.0; 3].into());
    let error = fit(&images, &FitOptions::default()).expect_err("length check");
    assert!(matches!(
        error,
        looklab_fit::FitError::SampleTrustLength {
            image: 0,
            found: 3,
            expected: 500
        }
    ));
}

#[cfg(feature = "long-tests")]
#[test]
fn down_weighted_samples_pull_less() {
    let options = FitOptions {
        seed: 4,
        run_gcv: false,
        ..FitOptions::default()
    };
    let mut images = pool(23, 3);
    let plain = fit(&images, &options).expect("plain");
    // Mute every sample whose scene is not near neutral, so only the neutral ones inform it.
    for image in &mut images {
        let n = image.samples.n();
        let mut trust = vec![1.0_f32; n];
        for (index, value) in trust.iter_mut().enumerate() {
            if index % 4 != 0 {
                *value = 0.01;
            }
        }
        image.sample_trust = Some(trust.into());
    }
    let shaded = fit(&images, &options).expect("shaded");
    let left = plain.look.coef_vector();
    let right = shaded.look.coef_vector();
    let changed = left
        .iter()
        .zip(right.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        changed > 1e-3,
        "per-sample trust had no effect on the fit ({changed})"
    );
}
