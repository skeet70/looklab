// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fits whose optimum sits on a coordinate bound: a tone plateau at `β = 0` and a clip `k`
//! at its lower bound.

#![cfg(feature = "synth")]

use std::sync::Arc;

use looklab_fit::synth::{self, LookSelector, SynthConfig};
use looklab_fit::{FitImage, FitOptions, FitResult, Look, StationarityCertificate, fit};
use looklab_model::Tone;
use looklab_samples::SampleSet;

const CLIP_K_MIN: f64 = 0.005;

fn options(seed: u64) -> FitOptions {
    FitOptions {
        seed,
        max_samples_per_image: 400,
        hessian_samples: 1600,
        max_sweeps: 64,
        sweep_budget: 4_000_000.0,
        early_samples_per_image: 80,
        ..FitOptions::default()
    }
}

fn config(seed: u64, clip_k: f64) -> SynthConfig {
    SynthConfig {
        seed,
        images: 4,
        samples_per_image: 400,
        noise_ucs: 0.3,
        clip_k,
        ..SynthConfig::default()
    }
}

fn certified_stationary(result: &FitResult) -> bool {
    result.diagnostics.converged
        && result
            .diagnostics
            .stationarity
            .as_ref()
            .is_some_and(|report| {
                matches!(
                    report.certificate,
                    StationarityCertificate::CertifiedStationary { .. }
                )
            })
}

fn certificate(result: &FitResult) -> String {
    format!(
        "converged {} sweeps {} certificate {:?}",
        result.diagnostics.converged,
        result.diagnostics.sweeps,
        result
            .diagnostics
            .stationarity
            .as_ref()
            .map(|report| report.certificate)
    )
}

fn increments(look: &Look) -> Vec<f64> {
    match &look.tone {
        Tone::Spline { beta, .. } => beta.to_vec(),
        Tone::Colorimetric => panic!("a fitted tone is a spline"),
    }
}

/// Encoded output brightness is capped at `KNEE`.
fn lower_white(image: &FitImage) -> FitImage {
    const KNEE: f32 = 0.75;
    let samples = &image.samples;
    let out: Vec<[f32; 3]> = samples
        .out_rgb()
        .iter()
        .map(|rgb| {
            let peak = rgb[0].max(rgb[1]).max(rgb[2]);
            if peak <= KNEE {
                return *rgb;
            }
            rgb.map(|value| value * KNEE / peak)
        })
        .collect();
    let mut lowered = image.clone();
    lowered.samples = Arc::new(
        SampleSet::new(
            samples.header().clone(),
            samples.in_rgb().to_vec(),
            out,
            samples.density_w().to_vec(),
            samples.flags().to_vec(),
        )
        .expect("lowered samples validate"),
    );
    lowered
}

#[test]
fn a_lowered_white_plateau_certifies_with_tone_increments_on_their_bound() {
    let truth = Look::colorimetric_spline().expect("colorimetric spline");
    let data = synth::dataset_with(
        &config(0xb0_0d, 0.03),
        &truth,
        &LookSelector::Single(&truth),
    );
    let images: Vec<FitImage> = data.images.iter().map(lower_white).collect();
    let result = fit(&images, &options(0xb0_0d)).expect("fit");
    let beta = increments(&result.look);
    let on_bound = beta.iter().filter(|value| **value == 0.0).count();
    eprintln!(
        "lowered white: {} increments at 0 of {}; β {beta:?}; {}",
        on_bound,
        beta.len(),
        certificate(&result)
    );
    assert!(
        on_bound > 0,
        "no tone increment reached its bound: {beta:?}"
    );
    assert!(
        certified_stationary(&result),
        "the plateau fit did not certify: {}",
        certificate(&result)
    );
}

#[test]
fn a_clip_below_its_range_certifies_at_the_lower_bound() {
    let truth = synth::truth_look(0xc11b);
    let data = synth::dataset_with(
        &config(0xc11b, 0.003),
        &truth,
        &LookSelector::Single(&truth),
    );
    let result = fit(&data.images, &options(0xc11b)).expect("fit");
    eprintln!(
        "clip below range: fitted k {:.9e}; {}",
        result.realization.clip_k,
        certificate(&result)
    );
    assert_eq!(result.realization.clip_k, CLIP_K_MIN);
    assert!(
        certified_stationary(&result),
        "the bound clip fit did not certify: {}",
        certificate(&result)
    );
}
