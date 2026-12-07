// SPDX-License-Identifier: AGPL-3.0-or-later
//! Prior-attributable bias accounting and the GCV sample count (docs/02 §4).

use super::*;
use crate::synth::{SynthConfig, dataset};

const FROZEN: ActiveColumns = ActiveColumns {
    image: false,
    mode: false,
    wb: false,
    clip: false,
    response: false,
};

/// Per-probe `|b_p|` with the domain barrier's gradient weighted by `barrier_weight`; the data
/// rows, priors and curvature are the same for every weight.
fn probe_bias(barrier_weight: f64) -> Vec<f64> {
    let data = dataset(&SynthConfig {
        images: 2,
        samples_per_image: 64,
        ..SynthConfig::default()
    });
    let options = FitOptions::default();
    let problem = Problem::new_with(&data.images, None, &options).expect("problem");
    let params = params_from_look(&problem, &data.truth);
    let lambdas = StageLambdas::default();
    let mut blocks = [make_joint_uncertainty_block(
        &problem.layout,
        FROZEN,
        Some(std::borrow::Cow::Owned(
            uncertainty_residual_mask(&problem, &params, FROZEN).expect("residual mask"),
        )),
    )];
    let pass = problem.pass_with_retained_rows(
        &params,
        FROZEN,
        &mut blocks,
        false,
        true,
        false,
        IntentFilter::All,
        true,
        true,
    );
    assert!(!pass.infeasible, "the synthetic truth is feasible");
    for value in &mut blocks[0].barrier_gradient {
        *value *= barrier_weight;
    }
    let penalty = joint_uncertainty_penalty(&problem, &lambdas, &blocks[0], false);
    let density = crate::density::build(&problem, &params, options.density_floor);
    let probes = uncertainty::probe_uncertainty(
        &problem,
        &params,
        &params.look(),
        uncertainty::scalar_gauge_rows(&problem, &blocks[0]),
        &mut blocks[0],
        &penalty,
        pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64,
        &lambdas,
        &pass.per_image_gradient,
        &density,
        &options,
        None,
        None,
        None,
    )
    .expect("probe uncertainty");
    probes.probes.iter().map(|probe| probe.bias_de).collect()
}

#[test]
fn prior_bias_carries_the_domain_barrier() {
    let biases: Vec<Vec<f64>> = [0.0, 1.0, 2.0, 3.0].map(probe_bias).into();
    let moved = biases[0]
        .iter()
        .zip(&biases[1])
        .map(|(without, with)| (with - without).abs())
        .fold(0.0_f64, f64::max);
    assert!(moved > 1e-6, "b_p ignores the barrier: {moved:.3e}");
    // `b_p` is affine in the barrier gradient, so `|b_p|²` is quadratic in its weight.
    for probe in 0..biases[0].len() {
        let squared: Vec<f64> = biases
            .iter()
            .map(|bias| bias[probe] * bias[probe])
            .collect();
        let third = squared[3] - 3.0 * squared[2] + 3.0 * squared[1] - squared[0];
        let scale = squared.iter().copied().fold(1e-12_f64, f64::max);
        assert!(
            third.abs() <= 1e-8 * scale,
            "probe {probe}: |b_p|² is not quadratic in the barrier weight: {third:.3e} of {scale:.3e}"
        );
    }
}

#[cfg(feature = "long-tests")]
#[derive(Clone, Copy, serde::Serialize)]
struct GrayReplicateReading {
    error_j: f64,
    sigma_j: f64,
    prior_correction_j: uncertainty::GrayPriorShift,
}

#[cfg(feature = "long-tests")]
#[derive(serde::Serialize)]
struct GrayReplicateArtifact<'a> {
    noise_seed: u64,
    generation: FitStateGeneration,
    theta: &'a [f64],
    lambdas: StageLambdas,
    output_space: looklab_color::RgbSpace,
    max_barrier_de: f64,
    gray: &'a std::collections::BTreeMap<looklab_model::probes::ProbeId, GrayReplicateReading>,
    measured: &'a [([f64; 3], [f64; 2])],
}

#[test]
fn joint_probe_curvature_is_positive_on_noisy_rows() {
    let data = dataset(&SynthConfig {
        images: 2,
        samples_per_image: 64,
        noise_ucs: 6.0,
        ..SynthConfig::default()
    });
    let options = FitOptions::default();
    let problem = Problem::new_with(&data.images, None, &options).expect("problem");
    let params = params_from_look(&problem, &data.truth);
    let mask = uncertainty_residual_mask(&problem, &params, FROZEN).expect("residual mask");
    let mut blocks = [make_joint_uncertainty_block(
        &problem.layout,
        FROZEN,
        Some(std::borrow::Cow::Owned(mask)),
    )];
    joint_uncertainty_pass(&problem, &params, FROZEN, &mut blocks).expect("joint pass");
    let block = &blocks[0];
    let h = &block.spd_hessian;
    let n = block.len();
    assert_eq!(h.len(), n * n);
    for i in 0..n {
        let diagonal = h[i * n + i];
        assert!(diagonal.is_finite() && diagonal >= 0.0);
        for j in 0..i {
            let cross = h[i * n + j];
            assert_eq!(cross, h[j * n + i], "asymmetry at ({i}, {j})");
            let product = diagonal * h[j * n + j];
            assert!(
                cross * cross <= product * (1.0 + 1e-12),
                "negative principal minor at ({i}, {j})"
            );
        }
    }
}

#[cfg(feature = "long-tests")]
/// The per-seed gray-axis mean detects a coherent signed shift across exposures.
/// Bonferroni-corrected integer-probe bounds detect localized bias at familywise 5%.
/// Neutral fixture rows span −4 to +2 EV; −5 and −6 probe the extrapolated toe.
#[test]
fn interior_barrier_does_not_bias_gray_axis_and_joint_sandwich_matches_replicate_spread() {
    const SEEDS: usize = 8;
    const EXPOSURES: [f64; 9] = [-6.0, -5.0, -4.0, -3.0, -2.0, -1.0, 0.0, 1.0, 2.0];
    const PROBE_T_LIMIT: f64 = 3.946_683_866_320_812;
    use looklab_model::probes::{ProbeGroup, ProbeId, v1};
    use std::collections::BTreeMap;
    let artifact_dir = std::env::var_os("LOOKLAB_GRAY_AXIS_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            tempfile::Builder::new()
                .prefix("looklab-gray-axis-")
                .tempdir()
                .expect("replicate artifact directory")
                .keep()
        });
    std::fs::create_dir_all(&artifact_dir).expect("replicate artifact directory");
    println!("gray-axis artifacts {}", artifact_dir.display());
    let config = SynthConfig {
        seed: 51,
        images: 14,
        samples_per_image: 120,
        ..SynthConfig::default()
    };
    let options = FitOptions {
        seed: 9,
        hessian_samples: 8_000,
        sweep_budget: 8_000_000.0,
        ..FitOptions::default()
    };
    let mut readings: BTreeMap<ProbeId, Vec<GrayReplicateReading>> = BTreeMap::new();
    let mut max_bias = 0.0_f64;
    let probes = v1();
    let mut replicates = Vec::new();
    let only_seed = std::env::var("LOOKLAB_REPLICATE_NOISE_SEED")
        .ok()
        .map(|value| value.parse::<u64>().expect("noise seed"));
    assert!(only_seed.is_none_or(|seed| (51..51 + SEEDS as u64).contains(&seed)));
    for seed in 51..51 + SEEDS as u64 {
        if only_seed.is_some_and(|selected| selected != seed) {
            continue;
        }
        let data = crate::synth::dataset_with_noise_seed(&config, seed);
        let (result, _) = run_inner(
            &data.images,
            &options,
            None,
            Vec::new(),
            Some(&data.truth),
            false,
            None,
            None,
            FitMode::Main,
            None,
        )
        .expect("fit");
        assert!(
            result.diagnostics.converged,
            "seed {seed}: {:?}",
            result.diagnostics.stationarity
        );
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let mut params = initial_params(&problem, &options);
        apply_look(&problem, &mut params, &result.look);
        for (i, image) in result.images.iter().enumerate() {
            params.theta[problem.layout.image(i)].copy_from_slice(&[
                image.exposure,
                image.wb_log_r,
                image.wb_log_b,
            ]);
        }
        for (i, (_, sigma)) in result.diagnostics.sigma_v.iter().enumerate() {
            params.theta[problem.layout.sigma_of(i)] = libm::log(*sigma);
        }
        for (i, mode) in problem.modes.iter().enumerate() {
            params.theta[problem.layout.mode_of(i)] = result
                .realization
                .exposure_offsets
                .iter()
                .find(|offset| offset.mode == *mode)
                .expect("mode offset")
                .offset;
        }
        params.theta[problem.layout.clip] = clip_coordinate(result.realization.clip_k);
        let active = ActiveColumns {
            response: false,
            ..ActiveColumns::ALL
        };
        let mask = uncertainty_residual_mask(&problem, &params, active).expect("residual mask");
        let mut blocks = [make_joint_uncertainty_block(
            &problem.layout,
            active,
            Some(std::borrow::Cow::Owned(mask)),
        )];
        let pass =
            joint_uncertainty_pass(&problem, &params, active, &mut blocks).expect("joint pass");
        assert!(
            !pass.infeasible,
            "seed {seed}: fitted endpoint is infeasible"
        );
        let penalty = joint_uncertainty_penalty(&problem, &result.lambdas, &blocks[0], false);
        let density = density::build(&problem, &params, options.density_floor);
        let (probe_uncertainty, bias) = uncertainty::measure_prior_bias(|| {
            uncertainty::probe_uncertainty(
                &problem,
                &params,
                &result.look,
                uncertainty::scalar_gauge_rows(&problem, &blocks[0]),
                &mut blocks[0],
                &penalty,
                1.0,
                &result.lambdas,
                &pass.per_image_gradient,
                &density,
                &options,
                None,
                None,
                Some(result.output_space),
            )
            .expect("joint probe uncertainty")
        });
        let shift = libm::pow(
            2.0,
            data.images
                .iter()
                .zip(&data.nuisances)
                .map(|(image, nuisance)| nuisance.exposure - image.exposure_hint)
                .sum::<f64>()
                / data.images.len() as f64,
        );
        let mut gray = BTreeMap::new();
        let mut measured = Vec::new();
        assert_eq!(probe_uncertainty.probes.len(), probes.probes.len());
        for (probe, estimate) in probes.probes.iter().zip(&probe_uncertainty.probes) {
            let actual = crate::post_clip(
                &data.truth,
                probe.xyz.scale(shift),
                result.output_space,
                data.clip_k,
            );
            let error: [f64; 3] =
                core::array::from_fn(|a| estimate.post_ucs.to_array()[a] - actual.to_array()[a]);
            let sigma = [
                libm::sqrt(estimate.post_covariance[0][0].max(0.0)),
                estimate.post_sigma_de,
            ];
            measured.push((error, sigma));
            if probe.group == ProbeGroup::GrayRamp {
                let reading = GrayReplicateReading {
                    error_j: error[0],
                    sigma_j: sigma[0],
                    prior_correction_j: bias.gray[&probe.id],
                };
                readings.entry(probe.id.clone()).or_default().push(reading);
                gray.insert(probe.id.clone(), reading);
            }
        }
        let path = artifact_dir.join(format!("seed-{seed}.json"));
        #[allow(clippy::disallowed_methods)]
        let file = std::fs::File::create(&path).expect("replicate artifact");
        serde_json::to_writer(
            file,
            &GrayReplicateArtifact {
                noise_seed: seed,
                generation: FitStateGeneration::CURRENT,
                theta: &params.theta,
                lambdas: result.lambdas,
                output_space: result.output_space,
                max_barrier_de: bias.max_barrier_de,
                gray: &gray,
                measured: &measured,
            },
        )
        .expect("serialize fitted replicate");
        println!(
            "seed {seed} barrier shift {} artifact {}",
            bias.max_barrier_de,
            path.display()
        );
        max_bias = max_bias.max(bias.max_barrier_de);
        replicates.push(measured);
    }
    if only_seed.is_some() {
        assert!(
            max_bias <= 0.05,
            "maximum canonical probe barrier shift {max_bias}"
        );
        return;
    }
    let required = EXPOSURES.map(|s| ProbeId::new(format!("gray-s{s:+.2}")));
    assert!(required.iter().all(|id| readings.contains_key(id)));
    let mut axis_errors = [0.0; SEEDS];
    let mut probes_unbiased = true;
    for (probe, values) in &readings {
        assert_eq!(values.len(), SEEDS);
        let mean =
            |f: fn(&GrayReplicateReading) -> f64| values.iter().map(f).sum::<f64>() / SEEDS as f64;
        let error = mean(|v| v.error_j);
        let spread = libm::sqrt(
            values
                .iter()
                .map(|v| {
                    let deviation = v.error_j - error;
                    deviation * deviation
                })
                .sum::<f64>()
                / (SEEDS - 1) as f64,
        );
        let se = spread / libm::sqrt(SEEDS as f64);
        let sigma = mean(|v| v.sigma_j);
        let coverage = mean(|v| f64::from(v.error_j.abs() <= 2.0 * v.sigma_j));
        let correction = uncertainty::GrayPriorShift {
            tone_identity: mean(|v| v.prior_correction_j.tone_identity),
            tone_smoothness: mean(|v| v.prior_correction_j.tone_smoothness),
            other: mean(|v| v.prior_correction_j.other),
            barrier: mean(|v| v.prior_correction_j.barrier),
            barrier_toe: mean(|v| v.prior_correction_j.barrier_toe),
            barrier_upper: mean(|v| v.prior_correction_j.barrier_upper),
            total: mean(|v| v.prior_correction_j.total),
        };
        println!(
            "gray-axis {} post-clip error {error} SE {se} spread {spread} mean sigma J' {sigma} coverage {coverage} signed prior correction {correction:?}",
            probe.as_str()
        );
        if required.contains(probe) {
            probes_unbiased &= error.abs() <= PROBE_T_LIMIT * se;
            for (axis_error, value) in axis_errors.iter_mut().zip(values) {
                *axis_error += value.error_j / EXPOSURES.len() as f64;
            }
        }
    }
    let axis_mean = axis_errors.iter().sum::<f64>() / SEEDS as f64;
    let axis_se = libm::sqrt(
        axis_errors
            .iter()
            .map(|error| (error - axis_mean) * (error - axis_mean))
            .sum::<f64>()
            / ((SEEDS - 1) * SEEDS) as f64,
    );
    println!("gray-axis coherent mean {axis_mean} SE {axis_se}");
    for gray in [true, false] {
        for metric in 0..2 {
            let mut count = 0;
            let mut unknown = 0;
            let mut spread_sum = 0.0;
            let mut sigma_sum = 0.0;
            let mut ratio_sum = 0.0;
            let mut covered = 0;
            for (i, probe) in probes.probes.iter().enumerate() {
                if probe.id.as_str().starts_with("gray-") != gray {
                    continue;
                }
                if replicates.iter().any(|seed| seed[i].1[metric] >= 1e14) {
                    unknown += 1;
                    continue;
                }
                let channels = if metric == 0 { 1 } else { 3 };
                let mut mean = [0.0; 3];
                for seed in &replicates {
                    for a in 0..channels {
                        mean[a] += seed[i].0[a] / SEEDS as f64;
                    }
                }
                let mut variance = 0.0;
                let mut probe_sigma_sq = 0.0;
                for seed in &replicates {
                    let (error, sigma) = seed[i];
                    let mut squared = 0.0;
                    for a in 0..channels {
                        let centered = error[a] - mean[a];
                        variance += centered * centered / (SEEDS - 1) as f64;
                        squared += error[a] * error[a];
                    }
                    covered += usize::from(libm::sqrt(squared) <= 2.0 * sigma[metric]);
                    probe_sigma_sq += sigma[metric] * sigma[metric] / SEEDS as f64;
                }
                spread_sum += variance;
                sigma_sum += probe_sigma_sq;
                ratio_sum += libm::sqrt(variance / probe_sigma_sq);
                count += 1;
            }
            let class = if gray { "gray" } else { "off-axis" };
            let metric = if metric == 0 { "J'" } else { "Delta E" };
            if count == 0 {
                println!("{class} {metric}: unassessed ({unknown} unknown)");
                assert!(gray, "off-axis probe uncertainty is unassessed");
                continue;
            }
            let spread = libm::sqrt(spread_sum / count as f64);
            let sampling_error = spread / libm::sqrt(2.0 * (SEEDS - 1) as f64);
            let sigma = libm::sqrt(sigma_sum / count as f64);
            let mean_ratio = ratio_sum / count as f64;
            let coverage = covered as f64 / (count * SEEDS) as f64;
            println!(
                "{class} {metric}: RMS sigma {sigma:.4}, RMS spread {spread:.4} +/- {sampling_error:.4}, arithmetic mean SD/sigma {mean_ratio:.4}, coverage {coverage:.4}, probes {count}, unknown {unknown}"
            );
            if !gray {
                assert!(
                    (sigma - spread).abs() <= sampling_error,
                    "{class} {metric}: stated sigma {sigma} differs from spread {spread} by more than {sampling_error}"
                );
                assert!(
                    coverage >= 0.90,
                    "{class} {metric}: 2sigma coverage {coverage}"
                );
            }
        }
    }
    assert!(
        max_bias <= 0.05,
        "maximum canonical probe barrier shift {max_bias}"
    );
    assert!(
        axis_mean.abs() <= 2.0 * axis_se,
        "gray-axis coherent mean {axis_mean} exceeds two standard errors ({axis_se})"
    );
    assert!(
        probes_unbiased,
        "integer gray probe exceeds its corrected bound"
    );
}

fn duplicated(image: &FitImage) -> FitImage {
    let samples = &image.samples;
    let mut header = samples.header().clone();
    header.n *= 2;
    let twice = |rows: &[[f32; 3]]| rows.iter().chain(rows).copied().collect::<Vec<_>>();
    let set = looklab_samples::SampleSet::new(
        header,
        twice(samples.in_rgb()),
        twice(samples.out_rgb()),
        samples
            .density_w()
            .iter()
            .chain(samples.density_w())
            .copied()
            .collect(),
        samples
            .flags()
            .iter()
            .chain(samples.flags())
            .copied()
            .collect(),
    )
    .expect("duplicated samples");
    let mut copy = image.clone();
    copy.samples = std::sync::Arc::new(set);
    copy
}

const GCV_KINDS: [BlockKind; 4] = [
    BlockKind::Tone,
    BlockKind::Tint,
    BlockKind::G,
    BlockKind::Residual,
];

fn gcv_lambdas(images: &[FitImage]) -> StageLambdas {
    let options = FitOptions::default();
    let problem = Problem::new_with(images, None, &options).expect("problem");
    let params = initial_params(&problem, &options);
    let mut blocks = vec![
        make_joint_tone_block(&problem, ActiveColumns::ALL),
        make_block(&problem, BlockKind::Tint, ActiveColumns::ALL),
        make_block(&problem, BlockKind::G, ActiveColumns::ALL),
        make_block(&problem, BlockKind::Residual, ActiveColumns::ALL),
    ];
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(&problem, block))
        .collect();
    let pass = problem.pass(
        &params,
        ActiveColumns::ALL,
        &mut blocks,
        false,
        false,
        false,
        IntentFilter::NativeOnly,
    );
    assert!(!pass.infeasible, "the initial Look is feasible");
    let mut lambdas = StageLambdas::default();
    choose_lambdas(
        &problem,
        &params,
        &pass,
        &blocks,
        &penalties,
        &mut lambdas,
        &options,
    )
    .expect("gcv");
    lambdas
}

#[test]
fn gcv_is_invariant_to_duplicating_every_pixel_row() {
    let data = dataset(&SynthConfig {
        images: 3,
        samples_per_image: 64,
        noise_ucs: 0.5,
        ..SynthConfig::default()
    });
    let doubled: Vec<FitImage> = data.images.iter().map(duplicated).collect();
    let original = gcv_lambdas(&data.images);
    let repeated = gcv_lambdas(&doubled);
    for kind in GCV_KINDS {
        let (left, right) = (lam(&original, kind), lam(&repeated, kind));
        assert!(left > 1e-12, "{kind:?}: GCV selected no λ");
        assert!(
            (left - right).abs() <= 1e-9 * left,
            "{kind:?}: λ {left:.9e} with each row once, {right:.9e} with each row twice"
        );
    }
}
