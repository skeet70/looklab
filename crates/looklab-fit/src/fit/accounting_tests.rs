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

/// Vary the domain barrier's gradient while keeping data rows, priors and curvature fixed.
fn probe_moments(barrier_weight: f64) -> ProbeUncertainty {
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
    uncertainty::probe_uncertainty(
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
    .expect("probe uncertainty")
}

#[test]
fn prior_bias_carries_the_domain_barrier() {
    let biases = [0.0, 1.0, 2.0, 3.0].map(|weight| {
        probe_moments(weight)
            .probes
            .into_iter()
            .map(|probe| probe.bias_de)
            .collect::<Vec<_>>()
    });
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

#[test]
fn saturated_white_probe_has_negligible_post_clip_sigma() {
    let probes = looklab_model::probes::v1();
    let white = probes
        .probes
        .iter()
        .position(|probe| probe.id.as_str() == "gray-s+5.00")
        .expect("white probe");
    let moments = probe_moments(1.0);
    let estimate = &moments.probes[white];
    assert_eq!(
        estimate.post_covariance_state,
        looklab_model::file::PostCovarianceState::Estimated
    );
    assert!(estimate.sigma_de > 1.0 && estimate.sigma_de < 1e14);
    assert!(
        estimate.post_sigma_de < 1e-3,
        "saturated white post-clip sigma {}",
        estimate.post_sigma_de
    );
}

#[cfg(feature = "long-tests")]
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct GrayReplicateReading {
    error_j: f64,
    sigma_j: f64,
    band_sigma_j: Option<f64>,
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
    band_sigmas: &'a [[f64; 2]],
    former_floor_active: &'a [bool],
}

#[cfg(feature = "long-tests")]
#[derive(serde::Deserialize)]
struct ReplicateEndpoint {
    noise_seed: u64,
    generation: FitStateGeneration,
    theta: Vec<f64>,
    lambdas: StageLambdas,
    output_space: looklab_color::RgbSpace,
}

#[cfg(feature = "long-tests")]
#[derive(serde::Deserialize)]
struct ReplicateReport {
    noise_seed: u64,
    generation: FitStateGeneration,
    theta: Vec<f64>,
    output_space: looklab_color::RgbSpace,
    max_barrier_de: f64,
    gray: std::collections::BTreeMap<looklab_model::probes::ProbeId, GrayReplicateReading>,
    measured: Vec<([f64; 3], [f64; 2])>,
    #[serde(default)]
    band_sigmas: Vec<[f64; 2]>,
    former_floor_active: Vec<bool>,
}

#[cfg(feature = "long-tests")]
fn read_replicate_artifact<T: serde::de::DeserializeOwned>(dir: &std::path::Path, seed: u64) -> T {
    #[allow(clippy::disallowed_methods)]
    let bytes = std::fs::read(dir.join(format!("seed-{seed}.json"))).expect("saved artifact");
    serde_json::from_slice(&bytes).expect("saved artifact")
}

#[cfg(feature = "long-tests")]
fn count_shoulder_channels(
    counts: &mut [[usize; 4]],
    probes: &looklab_model::probes::ProbeSet,
    params: &Params,
    look: &looklab_model::Look,
    space: looklab_color::RgbSpace,
) {
    let clip_k = params.clip_k();
    for (count, probe) in counts.iter_mut().zip(&probes.probes) {
        let channels = crate::predict::output_channels(look.eval(probe.xyz), space);
        let shoulder = channels
            .into_iter()
            .filter(|&x| looklab_model::clip::soft_clip_derivative(x, clip_k) < 0.25)
            .count();
        count[shoulder] += 1;
    }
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

/// The zero-mode, full-row frame is binding even at a resumed endpoint whose
/// nominal mode offset would support different grid coordinates.
#[test]
fn standalone_residual_frame_survives_resume_and_recertification() {
    let mut data = dataset(&SynthConfig {
        images: 2,
        samples_per_image: 48,
        ..SynthConfig::default()
    });
    data.images[1].exposure_mode = crate::types::ExposureModeId(1);
    data.images[1].nominal_mode_offset = 0.75.try_into().unwrap();
    let options = FitOptions {
        early_samples_per_image: 8,
        hessian_samples: 8,
        max_sweeps: 1,
        run_gcv: false,
        ..FitOptions::default()
    };
    let problem = Problem::new_with(&data.images, None, &options).expect("problem");
    let mut cold = initial_params(&problem, &options);
    seed_exposure_gauge(&problem, &mut cold, true, true).expect("gauge");
    assert_eq!(problem.nominal_mode_offsets[0].ev(), 0.75);
    assert_eq!(cold.mode_offset(0), 0.0);
    assert_eq!(cold.sigma(0), 1.5);
    let full = uncertainty_residual_mask(&problem, &cold, ActiveColumns::ALL)
        .expect("cold full-row support");
    let early_images = subsample_images(&data.images, options.early_samples_per_image);
    let early_problem = Problem::new_with(&early_images, None, &options).expect("early problem");
    let mut early_cold = initial_params(&early_problem, &options);
    seed_exposure_gauge(&early_problem, &mut early_cold, true, true).expect("early gauge");
    let early = uncertainty_residual_mask(&early_problem, &early_cold, ActiveColumns::ALL)
        .expect("early support");
    cold.theta[problem.layout.mode_of(0)] = 0.75;
    let nominal = uncertainty_residual_mask(&problem, &cold, ActiveColumns::ALL)
        .expect("nominal-offset support");
    let crossing = full
        .free()
        .iter()
        .zip(nominal.free())
        .position(|(&free, &shifted)| free && !shifted)
        .expect("nominal mode must remove a cold free coordinate");
    let omitted = full
        .free()
        .iter()
        .zip(early.free())
        .position(|(&free, &sampled)| free && !sampled)
        .expect("early subsample must omit a cold free coordinate");
    let residual = problem.layout.residual.clone();
    cold.theta[residual.start + crossing] = 0.01;
    cold.theta[residual.start + omitted] = 0.01;
    let dynamic = uncertainty_residual_mask(&problem, &cold, ActiveColumns::ALL)
        .expect("dynamic resume support");
    assert!(!dynamic.free()[crossing]);
    let checkpoint = checkpoint_state(
        &problem,
        &cold,
        options.initial_lambdas,
        STAGES.len() - 1,
        options.max_sweeps,
        1e-3,
        &options,
        &full,
        &[],
        false,
    );
    let (result, saved) = run_inner(
        &data.images,
        &options,
        None,
        Vec::new(),
        None,
        false,
        None,
        Some(&checkpoint),
        FitMode::Main,
        None,
    )
    .expect("resume and recertify");
    assert_eq!(result.realization.exposure_offsets[0].offset, 0.75);
    let endpoint = params_from_look(&problem, &result.look);
    assert_eq!(endpoint.theta[residual.start + crossing], 0.01);
    assert_eq!(endpoint.theta[residual.start + omitted], 0.01);
    assert!(!full.has_pinned_value(&endpoint.theta[residual.clone()]));
    let saved = saved.expect("nonstationary endpoint checkpoint");
    assert_eq!(saved.residual_mask, full.free());
    assert_eq!(&saved.theta[residual.clone()], &endpoint.theta[residual]);
    let work = result
        .diagnostics
        .stationarity
        .expect("recertification")
        .work
        .expect("resolved curvature frame");
    assert_eq!(work.residual_coordinates, full.count());
}

/// A warm Look is projected onto each training set's own full-row frame before
/// any step; the same Look can retain a coefficient in the parent fit but not
/// in a fold. A zero step budget isolates initialization from optimization.
#[test]
fn standalone_warm_look_projects_into_each_training_frame() {
    let data = dataset(&SynthConfig {
        images: 2,
        samples_per_image: 48,
        ..SynthConfig::default()
    });
    let options = FitOptions {
        sweep_budget: 0.0,
        early_samples_per_image: 8,
        hessian_samples: 8,
        run_gcv: false,
        ..FitOptions::default()
    };
    let subset = &data.images[..1];
    let parent = Problem::new_with(&data.images, None, &options).expect("parent problem");
    let fold = Problem::new_with(subset, None, &options).expect("fold problem");
    let cold_frame = |problem: &Problem| {
        let mut cold = initial_params(problem, &options);
        seed_exposure_gauge(problem, &mut cold, true, true).expect("gauge");
        let mask =
            uncertainty_residual_mask(problem, &cold, ActiveColumns::ALL).expect("full support");
        (cold, mask)
    };
    let (mut warm, parent_mask) = cold_frame(&parent);
    let (_, fold_mask) = cold_frame(&fold);
    let removed = parent_mask
        .free()
        .iter()
        .zip(fold_mask.free())
        .position(|(&parent, &fold)| parent && !fold)
        .expect("fold must exclude a parent coordinate");
    let retained = parent_mask
        .free()
        .iter()
        .zip(fold_mask.free())
        .position(|(&parent, &fold)| parent && fold)
        .expect("both fits need a free coordinate");
    let pinned = parent_mask
        .free()
        .iter()
        .zip(fold_mask.free())
        .position(|(&parent, &fold)| !parent && !fold)
        .expect("both fits need a pinned coordinate");
    for index in [removed, retained, pinned] {
        warm.theta[parent.layout.residual.start + index] = 0.01;
    }
    let look = warm.look();
    for (images, problem, mask, expected_removed) in [
        (&data.images[..], &parent, &parent_mask, 0.01),
        (subset, &fold, &fold_mask, 0.0),
    ] {
        let (result, state) = run_inner(
            images,
            &options,
            None,
            Vec::new(),
            Some(&look),
            false,
            None,
            None,
            FitMode::Main,
            None,
        )
        .expect("warm initialization");
        let params = params_from_look(problem, &result.look);
        let residual = problem.layout.residual.clone();
        let coefficients = &params.theta[residual.clone()];
        assert_eq!(coefficients[removed], expected_removed);
        assert_eq!(coefficients[retained], 0.01);
        assert_eq!(coefficients[pinned], 0.0);
        assert!(!mask.has_pinned_value(coefficients));
        let state = state.expect("budget checkpoint");
        assert_eq!(&state.theta[residual.clone()], coefficients);
        assert_eq!(state.residual_mask, mask.free());
    }
    // A mismatched frame and a nonzero pinned value are independently fatal
    // to resume admission. Neither can silently retain the active marker.
    let mut accepted = warm;
    parent_mask.pin(&mut accepted.theta[parent.layout.residual.clone()]);
    let checkpoint = checkpoint_state(
        &parent,
        &accepted,
        options.initial_lambdas,
        3,
        0,
        1e-3,
        &options,
        &parent_mask,
        &[],
        false,
    );
    let mut wrong_frame = checkpoint.clone();
    wrong_frame.residual_mask[pinned] = true;
    let mut wrong_value = checkpoint;
    wrong_value.theta[parent.layout.residual.start + pinned] = 0.01;
    for incompatible in [wrong_frame, wrong_value] {
        let (result, state) = run_inner(
            &data.images,
            &options,
            None,
            Vec::new(),
            None,
            false,
            None,
            Some(&incompatible),
            FitMode::Main,
            None,
        )
        .expect("restart incompatible checkpoint");
        let params = params_from_look(&parent, &result.look);
        assert_eq!(params.theta[parent.layout.residual.start + retained], 0.0);
        assert_eq!(params.theta[parent.layout.residual.start + pinned], 0.0);
        let state = state.expect("cold restart checkpoint");
        assert_eq!(state.stage, 0);
        assert_eq!(state.residual_mask, parent_mask.free());
    }
}

#[test]
fn standalone_initial_guess_rejects_infeasible_native_rows_without_mutation() {
    let data = dataset(&SynthConfig {
        images: 2,
        samples_per_image: 16,
        ..SynthConfig::default()
    });
    let options = FitOptions::default();
    let problem = Problem::new_with(&data.images, None, &options).expect("problem");
    let (mut params, mask) = standalone_reference(&problem, &options).expect("checked start");
    let index = problem.layout.residual.start
        + mask
            .free()
            .iter()
            .position(|&free| free)
            .expect("free coefficient");
    let mut feasible = params.clone();
    feasible.theta[index] = 0.01;
    let mut evaluations = 0;
    let mut sample_evaluations = SampleEvaluations::default();
    assert!(accept_standalone_guess(
        &problem,
        &mask,
        &mut params,
        feasible,
        &mut evaluations,
        &mut sample_evaluations,
        "test-feasible",
    ));
    assert_eq!(params.theta[index], 0.01);
    let admitted = params.theta.clone();
    let mut infeasible = params.clone();
    infeasible.theta[index] = 0.02;
    infeasible.theta[problem.layout.image(0).start + 1] = 1000.0;
    let pass = problem.pass(
        &infeasible,
        ActiveColumns::ALL,
        &mut [],
        false,
        false,
        false,
        IntentFilter::NativeOnly,
    );
    assert!(pass.infeasible || !pass.cost.is_finite());
    assert!(!accept_standalone_guess(
        &problem,
        &mask,
        &mut params,
        infeasible,
        &mut evaluations,
        &mut sample_evaluations,
        "test-infeasible",
    ));
    assert_eq!(params.theta, admitted);
}

#[cfg(feature = "long-tests")]
/// The per-seed gray-axis mean detects a coherent signed shift across exposures.
/// Bonferroni-corrected integer-probe bounds detect localized bias at familywise 5%.
/// Neutral fixture rows span −4 to +2 EV; −5 and −6 probe the extrapolated toe.
#[test]
fn interior_barrier_does_not_bias_gray_axis_and_joint_sandwich_matches_replicate_spread() {
    const EXPOSURES: [f64; 9] = [-6.0, -5.0, -4.0, -3.0, -2.0, -1.0, 0.0, 1.0, 2.0];
    let seeds = std::env::var("LOOKLAB_REPLICATE_SEEDS")
        .ok()
        .map_or(8, |value| value.parse::<usize>().expect("replicate count"));
    // Student-t quantile at 1 - 0.05/(2*EXPOSURES.len()), with seeds-1 degrees of freedom.
    let probe_t_limit = match seeds {
        8 => 3.946_683_866_320_812,
        30 => 2.995_912_281_724_532,
        _ => panic!("replicate count must be 8 or 30"),
    };
    use looklab_model::probes::{ProbeGroup, ProbeId, v1};
    use std::collections::BTreeMap;
    let report_dir = std::env::var_os("LOOKLAB_REPLICATE_REPORT_DIR").map(std::path::PathBuf::from);
    let artifact_dir = report_dir
        .clone()
        .or_else(|| {
            std::env::var_os("LOOKLAB_GRAY_AXIS_ARTIFACT_DIR").map(std::path::PathBuf::from)
        })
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
    let mut replicate_bands = Vec::new();
    let mut former_floor_active = vec![0_usize; probes.probes.len()];
    let mut shoulder_channels = vec![[0_usize; 4]; probes.probes.len()];
    let replay_dir = std::env::var_os("LOOKLAB_REPLICATE_REPLAY_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &replay_dir {
        assert_ne!(
            std::fs::canonicalize(dir).expect("saved directory"),
            std::fs::canonicalize(&artifact_dir).expect("artifact directory"),
            "replay must not overwrite saved endpoints"
        );
    }
    let only_seed = std::env::var("LOOKLAB_REPLICATE_NOISE_SEED")
        .ok()
        .map(|value| value.parse::<u64>().expect("noise seed"));
    assert!(report_dir.is_none() || (replay_dir.is_none() && only_seed.is_none()));
    assert!(only_seed.is_none_or(|seed| (51..51 + seeds as u64).contains(&seed)));
    for seed in 51..51 + seeds as u64 {
        if only_seed.is_some_and(|selected| selected != seed) {
            continue;
        }
        let data = crate::synth::dataset_with_noise_seed(&config, seed);
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let mut params = initial_params(&problem, &options);
        if let Some(dir) = &report_dir {
            let report: ReplicateReport = read_replicate_artifact(dir, seed);
            assert_eq!(report.noise_seed, seed);
            assert_eq!(report.generation, FitStateGeneration::CURRENT);
            assert_eq!(report.measured.len(), probes.probes.len());
            assert_eq!(report.former_floor_active.len(), probes.probes.len());
            params.theta.copy_from_slice(&report.theta);
            count_shoulder_channels(
                &mut shoulder_channels,
                &probes,
                &params,
                &params.look(),
                report.output_space,
            );
            for (count, active) in former_floor_active
                .iter_mut()
                .zip(report.former_floor_active)
            {
                *count += usize::from(active);
            }
            for (id, reading) in report.gray {
                readings.entry(id).or_default().push(reading);
            }
            max_bias = max_bias.max(report.max_barrier_de);
            let bands = if report.band_sigmas.is_empty() {
                report.measured.iter().map(|(_, sigma)| *sigma).collect()
            } else {
                report.band_sigmas
            };
            assert_eq!(bands.len(), probes.probes.len());
            replicate_bands.push(bands);
            replicates.push(report.measured);
            continue;
        }
        let (lambdas, output_space) = if let Some(dir) = &replay_dir {
            let saved: ReplicateEndpoint = read_replicate_artifact(dir, seed);
            assert_eq!(saved.noise_seed, seed);
            assert_eq!(saved.generation, FitStateGeneration::CURRENT);
            params.theta.copy_from_slice(&saved.theta);
            (saved.lambdas, saved.output_space)
        } else {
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
            (result.lambdas, result.output_space)
        };
        let look = params.look();
        count_shoulder_channels(
            &mut shoulder_channels,
            &probes,
            &params,
            &look,
            output_space,
        );
        let active = ActiveColumns {
            response: false,
            ..ActiveColumns::ALL
        };
        let (_, mask) = standalone_reference(&problem, &options).expect("residual frame");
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
        let penalty = joint_uncertainty_penalty(&problem, &lambdas, &blocks[0], false);
        let density = density::build(&problem, &params, options.density_floor);
        let (probe_uncertainty, bias) = uncertainty::measure_prior_bias(|| {
            uncertainty::probe_uncertainty(
                &problem,
                &params,
                &look,
                uncertainty::scalar_gauge_rows(&problem, &blocks[0]),
                &mut blocks[0],
                &penalty,
                1.0,
                &lambdas,
                &pass.per_image_gradient,
                &density,
                &options,
                None,
                None,
                Some(output_space),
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
        let mut band_sigmas = Vec::new();
        let mut seed_floor_active = Vec::new();
        assert_eq!(probe_uncertainty.probes.len(), probes.probes.len());
        for (i, (probe, estimate)) in probes
            .probes
            .iter()
            .zip(&probe_uncertainty.probes)
            .enumerate()
        {
            let active = estimate.band_sigma() < 1e14
                && estimate.post_band_sigma() < 0.25 * estimate.band_sigma();
            former_floor_active[i] += usize::from(active);
            seed_floor_active.push(active);
            let actual = crate::post_clip(
                &data.truth,
                probe.xyz.scale(shift),
                output_space,
                data.clip_k,
            );
            let error: [f64; 3] =
                core::array::from_fn(|a| estimate.post_ucs.to_array()[a] - actual.to_array()[a]);
            let sigma = [
                libm::sqrt(estimate.post_covariance[0][0].max(0.0)),
                estimate.post_sigma_de,
            ];
            measured.push((error, sigma));
            let band_sigma = [
                estimate.band_factor.sigma(
                    sigma[0],
                    &[
                        [estimate.sampling_covariance.post[0][0], 0.0, 0.0],
                        [0.0; 3],
                        [0.0; 3],
                    ],
                ),
                estimate.post_band_sigma(),
            ];
            band_sigmas.push(band_sigma);
            if probe.group == ProbeGroup::GrayRamp {
                let reading = GrayReplicateReading {
                    error_j: error[0],
                    sigma_j: sigma[0],
                    band_sigma_j: Some(band_sigma[0]),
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
                lambdas,
                output_space,
                max_barrier_de: bias.max_barrier_de,
                gray: &gray,
                measured: &measured,
                band_sigmas: &band_sigmas,
                former_floor_active: &seed_floor_active,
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
        replicate_bands.push(band_sigmas);
    }
    if only_seed.is_some() {
        if seeds == 8 {
            assert!(
                max_bias <= 0.05,
                "maximum canonical probe barrier shift {max_bias}"
            );
        }
        return;
    }
    println!(
        "knee probe | former-floor seeds | seeds with 0/1/2/3 channels c'<.25 | RMS spread ΔE | RMS sigma ΔE | 2sigma coverage"
    );
    let knee = core::array::from_fn::<_, 9, _>(|i| {
        ProbeId::new(format!("gray-s{:+.2}", 1.0 + i as f64 / 4.0))
    });
    for (i, probe) in probes.probes.iter().enumerate() {
        let knee_gray = knee.contains(&probe.id);
        if !knee_gray && (probe.group == ProbeGroup::GrayRamp || former_floor_active[i] == 0) {
            continue;
        }
        if replicates.iter().any(|seed| seed[i].1[1] >= 1e14) {
            println!(
                "{} | {} | {:?} | unknown",
                probe.id.as_str(),
                former_floor_active[i],
                shoulder_channels[i]
            );
            continue;
        }
        let mean: [f64; 3] = core::array::from_fn(|a| {
            replicates.iter().map(|seed| seed[i].0[a]).sum::<f64>() / seeds as f64
        });
        let mut variance = 0.0;
        let mut sigma_sq = 0.0;
        let mut covered = 0;
        for (seed, band) in replicates.iter().zip(&replicate_bands) {
            let (error, sigma) = seed[i];
            variance += (0..3)
                .map(|a| {
                    let centered = error[a] - mean[a];
                    centered * centered
                })
                .sum::<f64>();
            sigma_sq += sigma[1] * sigma[1];
            covered += usize::from(
                libm::sqrt(error.iter().map(|e| e * e).sum::<f64>()) <= 2.0 * band[i][1] + 0.01,
            );
        }
        let spread = libm::sqrt(variance / (seeds - 1) as f64);
        let sigma = libm::sqrt(sigma_sq / seeds as f64);
        println!(
            "{} | {} | {:?} | {spread:.6e} | {sigma:.6e} | {covered}/{seeds}",
            probe.id.as_str(),
            former_floor_active[i],
            shoulder_channels[i]
        );
    }
    let required = EXPOSURES.map(|s| ProbeId::new(format!("gray-s{s:+.2}")));
    assert!(required.iter().all(|id| readings.contains_key(id)));
    let mut axis_errors = vec![0.0; seeds];
    let mut probes_unbiased = true;
    for (probe, values) in &readings {
        assert_eq!(values.len(), seeds);
        let mean =
            |f: fn(&GrayReplicateReading) -> f64| values.iter().map(f).sum::<f64>() / seeds as f64;
        let error = mean(|v| v.error_j);
        let spread = libm::sqrt(
            values
                .iter()
                .map(|v| {
                    let deviation = v.error_j - error;
                    deviation * deviation
                })
                .sum::<f64>()
                / (seeds - 1) as f64,
        );
        let se = spread / libm::sqrt(seeds as f64);
        let sigma = mean(|v| v.sigma_j);
        let coverage = mean(|v| {
            f64::from(v.error_j.abs() <= 2.0 * v.band_sigma_j.unwrap_or(v.sigma_j) + 0.01)
        });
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
            probes_unbiased &= error.abs() <= probe_t_limit * se;
            for (axis_error, value) in axis_errors.iter_mut().zip(values) {
                *axis_error += value.error_j / EXPOSURES.len() as f64;
            }
        }
    }
    let axis_mean = axis_errors.iter().sum::<f64>() / seeds as f64;
    let axis_se = libm::sqrt(
        axis_errors
            .iter()
            .map(|error| (error - axis_mean) * (error - axis_mean))
            .sum::<f64>()
            / ((seeds - 1) * seeds) as f64,
    );
    println!("gray-axis coherent mean {axis_mean} SE {axis_se}");
    for gray in [true, false] {
        for metric in 0..2 {
            let mut count = 0;
            let mut unknown = 0;
            let mut spread_sum = 0.0;
            let mut sigma_sum = 0.0;
            let mut ratio_sum = 0.0;
            let mut ratio_count = 0;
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
                        mean[a] += seed[i].0[a] / seeds as f64;
                    }
                }
                let mut variance = 0.0;
                let mut probe_sigma_sq = 0.0;
                for (seed, band) in replicates.iter().zip(&replicate_bands) {
                    let (error, sigma) = seed[i];
                    let mut squared = 0.0;
                    for a in 0..channels {
                        let centered = error[a] - mean[a];
                        variance += centered * centered / (seeds - 1) as f64;
                        squared += error[a] * error[a];
                    }
                    covered += usize::from(libm::sqrt(squared) <= 2.0 * band[i][metric] + 0.01);
                    probe_sigma_sq += sigma[metric] * sigma[metric] / seeds as f64;
                }
                spread_sum += variance;
                sigma_sum += probe_sigma_sq;
                if probe_sigma_sq > 0.0 || variance > 0.0 {
                    ratio_sum += libm::sqrt(variance / probe_sigma_sq);
                    ratio_count += 1;
                }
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
            let sampling_error = spread / libm::sqrt(2.0 * (seeds - 1) as f64);
            let sigma = libm::sqrt(sigma_sum / count as f64);
            let mean_ratio = ratio_sum / ratio_count as f64;
            let coverage = covered as f64 / (count * seeds) as f64;
            println!(
                "{class} {metric}: RMS sigma {sigma:.4}, RMS spread {spread:.4} +/- {sampling_error:.4}, arithmetic mean SD/sigma {mean_ratio:.4}, coverage {coverage:.4}, probes {count}, unknown {unknown}"
            );
            if !gray && seeds == 8 {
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
    println!(
        "replicate bias: max barrier shift {max_bias}, integer probes within t={probe_t_limit}: {probes_unbiased}"
    );
    if seeds == 30 {
        return;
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
        0,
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
