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
    let mut blocks = vec![
        make_look_block(&problem.layout, FROZEN),
        make_block(&problem, BlockKind::Residual, FROZEN),
    ];
    let mut pass = problem.pass_with_retained_rows(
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
    for sample in &mut pass.residual_samples {
        for value in &mut sample.penalty_gradient {
            *value *= barrier_weight;
        }
    }
    let penalty = double(combined_look_penalty(
        &problem,
        &problem.layout,
        &lambdas,
        blocks[0].len(),
        false,
    ));
    let density = crate::density::build(&problem, &params, options.density_floor);
    let probes = uncertainty::probe_uncertainty(
        &problem,
        &params,
        &params.look(),
        &mut blocks[0],
        &penalty,
        pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64,
        &lambdas,
        &pass.per_image_gradient,
        &density,
        ResidualSamples::Slice(&pass.residual_samples),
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
