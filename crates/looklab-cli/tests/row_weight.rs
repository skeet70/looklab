// SPDX-License-Identifier: AGPL-3.0-or-later
//! The objective's row weight (docs/02 §4.1) on a compact copy of the weighting study's
//! population: density-sampled rows from a natural chroma distribution, rendered through a
//! known Look with Student-t noise. The synthetic fixtures elsewhere store unit weights, where
//! both row weights coincide; these are the recovery, coverage and trust gates that carry the
//! sampler's weights.

use std::sync::Arc;

use looklab_color::ucs::{Ucs, UcsSpace, delta_e_ucs, ucs_to_jmh};
use looklab_color::{Mat3, Rgb, RgbSpace, Xyz};
use looklab_fit::{
    FitImage, FitOptions, FitResult, LookInput, RowWeight, StationarityCertificate, Verdict, fit,
    post_clip, synth,
};
use looklab_model::composition::ucs_to_xyz;
use looklab_model::solve::reference_model;
use looklab_model::{Look, soft_clip};
use looklab_prep::{Image3, MaskOptions, SampleParams, build_mask, select_pixels};
use looklab_samples::{
    InputSpace, OutputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion, SampleFlags,
    SampleHeader, SampleSet,
};
use rand_chacha::rand_core::{RngCore, SeedableRng};
use rand_chacha::{ChaCha12Rng, ChaCha20Rng};

/// The study's first population seed.
const SEED: u64 = 1;
/// The study's truth, the same for every seed.
const TRUTH_SEED: u64 = 0x5eed_1234;
const IMAGES: usize = 8;
const WIDTH: u32 = 200;
const HEIGHT: u32 = 160;
/// Keeps the study's ratio of selected rows to pixels (4,000 of 160,000).
const MAX_SAMPLES: u32 = 800;
const EXPOSURE_SD: f64 = 0.25;
const WB_SD: f64 = 0.015;
const HINT_SD: f64 = 0.08;
const NOISE_UCS: f64 = 1.0;
const NU: f64 = 4.0;
/// Upper input-chroma edges of the study's bands; the last two are the vivid bands.
const BAND_EDGES: [f64; 5] = [2.0, 10.0, 20.0, 30.0, f64::INFINITY];
const VIVID_BANDS: usize = 3;
/// Draws for the Monte Carlo nominal coverage rate.
const NOMINAL_DRAWS: usize = 20_000;
const OUTPUT: RgbSpace = RgbSpace::Srgb;

fn uniform(rng: &mut impl RngCore) -> f64 {
    (rng.next_u32() as f64 + 0.5) / (u32::MAX as f64 + 1.0)
}

fn gaussian(rng: &mut impl RngCore) -> f64 {
    let u1 = uniform(rng);
    let u2 = uniform(rng);
    libm::sqrt(-2.0 * libm::log(u1)) * libm::cos(2.0 * core::f64::consts::PI * u2)
}

fn student_t(rng: &mut impl RngCore) -> f64 {
    let z = gaussian(rng);
    let chi_square = 2.0 * (-libm::log(uniform(rng)) - libm::log(uniform(rng)));
    z * libm::sqrt(NU / chi_square.max(1e-12))
}

fn d65() -> Xyz {
    Xyz::new(0.950_455_927_051_671_6, 1.0, 1.089_057_750_759_878_4)
}

/// sRGB primaries perturbed by 1% and rebalanced to D65 white, as `synth` builds cameras.
fn camera_matrix(rng: &mut impl RngCore) -> Mat3 {
    let base = RgbSpace::Srgb.to_xyz_matrix();
    let mut matrix = Mat3(core::array::from_fn(|row| {
        core::array::from_fn(|column| base.0[row][column] * (1.0 + 0.01 * gaussian(rng)))
    }));
    let ones = matrix.mul_vec([1.0, 1.0, 1.0]);
    let white = d65();
    let scale = [white.x / ones[0], white.y / ones[1], white.z / ones[2]];
    for (row, factor) in matrix.0.iter_mut().zip(scale) {
        for value in row.iter_mut() {
            *value *= factor;
        }
    }
    matrix
}

/// A Rec.2020-linear mix of grey and a random colour at a natural luminance: about 3% of pixels
/// have input chroma at least 20, and 0.5% at least 30.
fn scene_colour(rng: &mut impl RngCore) -> Xyz {
    let pick = uniform(rng);
    let t = if pick < 0.30 {
        0.04 * uniform(rng)
    } else if pick < 0.985 {
        0.5 * libm::pow(uniform(rng), 2.0)
    } else {
        0.5 + 0.5 * uniform(rng)
    };
    let colour = [uniform(rng), uniform(rng), uniform(rng)];
    let grey = RgbSpace::Rec2020
        .rgb_linear_to_xyz(Rgb::from_array(colour))
        .y;
    let mixed: [f64; 3] = core::array::from_fn(|c| (1.0 - t) * grey + t * colour[c]);
    let xyz = RgbSpace::Rec2020.rgb_linear_to_xyz(Rgb::from_array(mixed));
    let s = (-0.7 + 1.4 * gaussian(rng)).clamp(-6.0, 2.5);
    xyz.scale(0.18 * libm::exp2(s) / xyz.y.max(1e-12))
}

struct Row {
    xyz: Xyz,
    rgb: [f32; 3],
    density: f32,
}

struct Image {
    transform: Mat3,
    exposure: f64,
    hint: f64,
    rows: Vec<Row>,
}

/// Prep's density sampler over each synthetic image; `density` is its stored inclusion weight.
fn population() -> Vec<Image> {
    let mut rng = ChaCha20Rng::seed_from_u64(SEED ^ 0x9e37_79b9_7f4a_7c15);
    (0..IMAGES)
        .map(|image_index| {
            let transform = camera_matrix(&mut rng);
            let inverse = transform.inverse().expect("camera matrix inverts");
            let exposure = EXPOSURE_SD * gaussian(&mut rng);
            let wb_log_r = WB_SD * gaussian(&mut rng);
            let wb_log_b = WB_SD * gaussian(&mut rng);
            let hint = exposure + HINT_SD * gaussian(&mut rng);
            let gain = libm::exp2(exposure);
            let n = (WIDTH * HEIGHT) as usize;
            let mut xyz = Vec::with_capacity(n);
            let mut data = Vec::with_capacity(n);
            for _ in 0..n {
                let colour = scene_colour(&mut rng);
                let camera = inverse.mul_vec([colour.x, colour.y, colour.z]);
                let camera = [
                    camera[0] / (gain * libm::exp(wb_log_r)),
                    camera[1] / gain,
                    camera[2] / (gain * libm::exp(wb_log_b)),
                ];
                xyz.push(colour);
                data.push(camera.map(|value| value.clamp(-0.4, 32.0) as f32));
            }
            let image = Image3::new(WIDTH, HEIGHT, data.clone()).expect("image");
            let mask = build_mask(
                &image,
                &MaskOptions {
                    border_fraction: 0.0,
                    gradient_percentile: 1.0,
                },
            );
            let params = SampleParams {
                max_samples: MAX_SAMPLES,
                ..SampleParams::default()
            };
            let mut selection_rng =
                ChaCha20Rng::seed_from_u64(SEED.wrapping_mul(1_000) + image_index as u64);
            let selection = select_pixels(&image, &mask, &transform, &params, &mut selection_rng)
                .expect("selection");
            let rows = selection
                .indices()
                .iter()
                .zip(selection.density_w())
                .map(|(&index, &density)| Row {
                    xyz: xyz[index],
                    rgb: data[index],
                    density,
                })
                .collect();
            Image {
                transform,
                exposure,
                hint,
                rows,
            }
        })
        .collect()
}

/// The Look's output with CAM16-UCS noise added before the soft clip.
fn render(look: &Look, xyz: Xyz, noise: [f64; 3]) -> Option<[f32; 3]> {
    let clean = look.eval(xyz);
    let noisy = Ucs::new(clean.j + noise[0], clean.a + noise[1], clean.b + noise[2]);
    let linear =
        OUTPUT.xyz_to_rgb_linear(reference_model().jmh_to_xyz(ucs_to_jmh(noisy, UcsSpace::Ucs)));
    let out = [linear.r, linear.g, linear.b].map(|v| soft_clip(v, look.clip.k) as f32);
    out.iter().all(|v| v.is_finite()).then_some(out)
}

/// docs/02 §3.4's identification rule: every pre-clip channel strictly inside (0, 1) with clip
/// derivative at least 0.25.
fn clip_free(look: &Look, xyz: Xyz) -> bool {
    let pre = OUTPUT.xyz_to_rgb_linear(ucs_to_xyz(look.eval(xyz)));
    let h = 1e-6;
    [pre.r, pre.g, pre.b].iter().all(|&v| {
        v > 0.0
            && v < 1.0
            && (soft_clip(v + h, look.clip.k) - soft_clip(v - h, look.clip.k)) / (2.0 * h) >= 0.25
    })
}

fn header(n: usize) -> SampleHeader {
    SampleHeader {
        n: n as u32,
        input_space: InputSpace::CameraRgbWbLinear,
        output_space: OutputSpace::Srgb,
        wb_multipliers: [1.0, 1.0, 1.0],
        cct_hint_k: 0.0,
        exposure_hint_ev: 0.0,
        rerender_group: None,
        prep_version: PrepVersion::new(0),
        prior_transform_version: PriorTransformVersion::new(0),
        prep_params_hash: PrepParamsHash::new([0; 32]),
    }
}

struct Readout {
    band: usize,
    error: f64,
    sigma: f64,
    covariance: [[f64; 3]; 3],
}

/// The clip-free canonical probes: ΔE against truth, with the fitted exposure gauge mapped back
/// to the truth's, and the stated post-clip band σ and band covariance.
fn readout(result: &FitResult, images: &[Image], truth: &Look) -> Vec<Readout> {
    let mut shifts: Vec<f64> = result
        .images
        .iter()
        .zip(images)
        .map(|(fitted, image)| fitted.exposure - image.exposure)
        .collect();
    shifts.sort_by(f64::total_cmp);
    let shift = libm::exp2(shifts[shifts.len() / 2]);
    looklab_model::probes::v1()
        .probes
        .iter()
        .zip(&result.probes.probes)
        .filter(|(probe, _)| clip_free(truth, probe.xyz))
        .map(|(probe, estimate)| {
            let c_in = LookInput::new(probe.xyz).c_in;
            let fitted = post_clip(
                &result.look,
                probe.xyz.scale(shift),
                result.output_space,
                result.realization.clip_k,
            );
            Readout {
                band: BAND_EDGES
                    .iter()
                    .position(|edge| c_in < *edge)
                    .expect("finite input chroma"),
                error: delta_e_ucs(fitted, post_clip(truth, probe.xyz, OUTPUT, truth.clip.k)),
                sigma: estimate.post_band_sigma(),
                covariance: estimate
                    .band_factor
                    .covariance(estimate.post_covariance, estimate.sampling_covariance.post),
            }
        })
        .collect()
}

fn vivid_error(readout: &[Readout]) -> f64 {
    let errors: Vec<f64> = readout
        .iter()
        .filter(|probe| probe.band >= VIVID_BANDS)
        .map(|probe| probe.error)
        .collect();
    assert!(!errors.is_empty(), "no clip-free vivid probes");
    errors.iter().sum::<f64>() / errors.len() as f64
}

/// `P(zᵀΣz ≤ σ²)` for standard normal `z`: the rate at which an error drawn from `N(0, Σ)` lies
/// within `σ`.
fn nominal(draws: &[[f64; 3]], covariance: &[[f64; 3]; 3], sigma: f64) -> f64 {
    let inside = draws
        .iter()
        .filter(|z| {
            let quadratic: f64 = (0..3)
                .map(|i| (0..3).map(|j| z[i] * covariance[i][j] * z[j]).sum::<f64>())
                .sum();
            quadratic <= sigma * sigma
        })
        .count();
    inside as f64 / draws.len() as f64
}

/// The population rendered with each image's Look and noise scale; the noise stream is the
/// study's, whatever the scales.
fn fit_images(images: &[Image], looks: &[&Look], noise: &[f64]) -> Vec<FitImage> {
    let mut rng = ChaCha12Rng::seed_from_u64(SEED ^ 0x0bad_c0de_1234_5678);
    images
        .iter()
        .zip(looks)
        .zip(noise)
        .map(|((image, look), scale)| {
            let mut in_rgb = Vec::with_capacity(image.rows.len());
            let mut out_rgb = Vec::with_capacity(image.rows.len());
            let mut density = Vec::with_capacity(image.rows.len());
            for row in &image.rows {
                let noise = [0; 3].map(|_| student_t(&mut rng) * scale);
                let Some(output) = render(look, row.xyz, noise) else {
                    continue;
                };
                in_rgb.push(row.rgb);
                out_rgb.push(output);
                density.push(row.density);
            }
            let n = in_rgb.len();
            let samples = SampleSet::new(
                header(n),
                in_rgb,
                out_rgb,
                density,
                vec![SampleFlags::NONE; n],
            )
            .expect("sample set");
            let mut fit_image = FitImage::new(Arc::new(samples), image.transform);
            fit_image.exposure_hint = image.hint;
            fit_image
        })
        .collect()
}

fn run(fit_images: &[FitImage], row_weight: RowWeight) -> FitResult {
    let options = FitOptions {
        seed: SEED,
        sweep_budget: f64::MAX,
        row_weight,
        ..FitOptions::default()
    };
    fit(fit_images, &options).expect("fit")
}

#[test]
fn square_root_row_weights_recover_vivid_probes_better_than_stored_weights() {
    let images = population();
    let truth = synth::truth_look(TRUTH_SEED);
    let fit_images = fit_images(&images, &[&truth; IMAGES], &[NOISE_UCS; IMAGES]);

    let stored = run(&fit_images, RowWeight::StoredInclusion);
    assert!(stored.diagnostics.converged, "stored-weight fit converges");
    let root = run(&fit_images, RowWeight::SqrtInclusion);
    let certificate = root
        .diagnostics
        .stationarity
        .map(|report| report.certificate);
    assert!(
        matches!(
            certificate,
            Some(StationarityCertificate::CertifiedStationary { .. })
        ),
        "square-root fit certificate {certificate:?}"
    );

    let stored_error = vivid_error(&readout(&stored, &images, &truth));
    let root_readout = readout(&root, &images, &truth);
    let root_error = vivid_error(&root_readout);
    assert!(
        root_error < stored_error,
        "vivid-probe ΔE: square root {root_error:.4}, stored {stored_error:.4}"
    );

    // docs/02 §4.1: in every band the share of clip-free probes within their stated σ reaches
    // the Gaussian rate their band covariances imply.
    let mut draw_rng = ChaCha12Rng::seed_from_u64(7);
    let draws: Vec<[f64; 3]> = (0..NOMINAL_DRAWS)
        .map(|_| [0; 3].map(|_| gaussian(&mut draw_rng)))
        .collect();
    for band in 0..BAND_EDGES.len() {
        let probes: Vec<&Readout> = root_readout
            .iter()
            .filter(|probe| probe.band == band)
            .collect();
        assert!(!probes.is_empty(), "band {band} has clip-free probes");
        let count = probes.len() as f64;
        let coverage = probes
            .iter()
            .filter(|probe| probe.error <= probe.sigma)
            .count() as f64
            / count;
        let expected = probes
            .iter()
            .map(|probe| nominal(&draws, &probe.covariance, probe.sigma))
            .sum::<f64>()
            / count;
        assert!(
            coverage >= expected,
            "band {band}: 1σ coverage {coverage:.4} below the nominal {expected:.4}"
        );
    }
}

/// The image rendered through a perturbed Look.
const MISLABELLED: usize = 2;
/// The image rendered with [`NOISY_SCALE`] times the pool's noise.
const NOISY: usize = 5;
const NOISY_SCALE: f64 = 3.0;

/// The weighted trust control (docs/02 §4.4). The mislabelled image may be down-weighted or
/// quarantined: its z sits near the threshold between them.
#[test]
fn square_root_row_weights_accept_honest_images_and_catch_planted_ones() {
    let images = population();
    let truth = synth::truth_look(TRUTH_SEED);
    let mislabel = synth::perturbed_look(&truth);
    let mut looks = [&truth; IMAGES];
    looks[MISLABELLED] = &mislabel;
    let mut noise = [NOISE_UCS; IMAGES];
    noise[NOISY] = NOISY_SCALE * NOISE_UCS;
    let result = run(
        &fit_images(&images, &looks, &noise),
        RowWeight::SqrtInclusion,
    );
    assert_eq!(result.image_stats.len(), IMAGES);
    for (index, stats) in result.image_stats.iter().enumerate() {
        let caught = match index {
            MISLABELLED => stats.verdict != Verdict::Accept,
            NOISY => stats.verdict == Verdict::Quarantine,
            _ => stats.verdict == Verdict::Accept,
        };
        assert!(caught, "image {index}: {stats:?}");
    }
}
