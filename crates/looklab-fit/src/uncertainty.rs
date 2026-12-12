// SPDX-License-Identifier: AGPL-3.0-or-later
//! Image-clustered sandwich uncertainty and probe support (docs/02 §5).

use looklab_model::basis::RESIDUAL_GRID;
use looklab_model::{Look, LookInput};

use crate::layout::Params;
use crate::predict::{Jac, evaluate_probe, evaluate_probe_with_exposure};
use crate::problem::{BlockAcc, Problem};
use crate::solve::{factor_in_place, solve_four_in_place, solve_in_place};
use crate::types::{
    Density, FitError, FitOptions, PreviousSupport, ProbeEstimate, ProbeUncertainty, Result,
};

#[cfg(all(test, feature = "long-tests"))]
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct GrayPriorShift {
    pub tone_identity: f64,
    pub tone_smoothness: f64,
    pub other: f64,
    pub barrier: f64,
    pub barrier_toe: f64,
    pub barrier_upper: f64,
    pub total: f64,
}

#[cfg(all(test, feature = "long-tests"))]
#[derive(Debug, serde::Serialize)]
pub(crate) struct PriorBiasReport {
    pub max_barrier_de: f64,
    pub gray: std::collections::BTreeMap<looklab_model::probes::ProbeId, GrayPriorShift>,
    probes: usize,
}

#[cfg(all(test, feature = "long-tests"))]
thread_local! {
    static PRIOR_BIAS_REPORT: core::cell::RefCell<Option<PriorBiasReport>> = const { core::cell::RefCell::new(None) };
}

#[cfg(all(test, feature = "long-tests"))]
pub(crate) fn measure_prior_bias<T>(fit: impl FnOnce() -> T) -> (T, PriorBiasReport) {
    PRIOR_BIAS_REPORT.replace(Some(PriorBiasReport {
        max_barrier_de: 0.0,
        gray: std::collections::BTreeMap::new(),
        probes: 0,
    }));
    let result = fit();
    let report = PRIOR_BIAS_REPORT.replace(None).expect("prior bias");
    assert_eq!(report.probes, looklab_model::probes::V1_PROBE_COUNT);
    (result, report)
}

#[cfg(all(test, feature = "long-tests"))]
fn record_prior_bias(
    probe: &looklab_model::probes::Probe,
    barrier: impl FnOnce() -> [f64; 3],
    gray: impl FnOnce(f64) -> GrayPriorShift,
) {
    PRIOR_BIAS_REPORT.with_borrow_mut(|report| {
        if let Some(report) = report {
            let value = barrier();
            let magnitude = libm::sqrt(value.iter().map(|x| x * x).sum());
            assert!(magnitude.is_finite());
            report.max_barrier_de = report.max_barrier_de.max(magnitude);
            report.probes += 1;
            if probe.group == looklab_model::probes::ProbeGroup::GrayRamp {
                let shift = gray(value[0]);
                assert!(
                    [
                        shift.tone_identity,
                        shift.tone_smoothness,
                        shift.other,
                        shift.barrier,
                        shift.barrier_toe,
                        shift.barrier_upper,
                        shift.total
                    ]
                    .into_iter()
                    .all(f64::is_finite),
                    "non-finite prior correction at {}",
                    probe.id.as_str()
                );
                report.gray.insert(probe.id.clone(), shift);
            }
        }
    });
}

/// Variance stored for a probe whose covariance is a finite fallback; support stays off.
const UNKNOWN_VARIANCE: f64 = 1.0e30;

pub(crate) const UNKNOWN_POST_COVARIANCE: [[f64; 3]; 3] = [
    [UNKNOWN_VARIANCE, 0.0, 0.0],
    [0.0, UNKNOWN_VARIANCE, 0.0],
    [0.0, 0.0, UNKNOWN_VARIANCE],
];

pub(crate) fn mark_partly_clipped(probe: &mut ProbeEstimate) {
    probe.post_covariance_state = looklab_model::file::PostCovarianceState::PartlyClipped;
    probe.post_covariance = UNKNOWN_POST_COVARIANCE;
    probe.sampling_covariance.post = [[0.0; 3]; 3];
    probe.model_error.post = [[0.0; 3]; 3];
    probe.post_sigma_de = (3.0 * UNKNOWN_VARIANCE).sqrt();
    probe.supported_sigma = false;
    probe.supported = false;
    probe.support_withheld = true;
    probe.pre_clip_reliable = false;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SupportFlags {
    pub sigma: bool,
    pub density: bool,
    pub clusters: bool,
    pub bias: bool,
}

impl SupportFlags {
    pub fn all(self) -> bool {
        self.sigma && self.density && self.clusters && self.bias
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mark_support(
    sigma: f64,
    bias: f64,
    density: f64,
    clusters: usize,
    floor: f64,
    previous_sigma: bool,
    previous_bias: bool,
    options: &FitOptions,
) -> SupportFlags {
    let sigma_limit = if previous_sigma {
        options.support_sigma_exit
    } else {
        options.support_sigma
    };
    let bias_enter = options.bias_fraction * options.support_sigma;
    let bias_limit = if previous_bias {
        1.1 * bias_enter
    } else {
        bias_enter
    };
    SupportFlags {
        sigma: sigma <= sigma_limit,
        density: density >= floor,
        clusters: clusters >= options.min_probe_clusters,
        bias: bias <= bias_limit,
    }
}

const CLUSTER_S: f64 = 0.75;
const CLUSTER_HUE_DEG: f64 = 20.0;
const CLUSTER_C: f64 = 12.0;

#[derive(Clone, Copy)]
struct ClusterSample {
    image: u32,
    s: f64,
    h: f64,
    c: f64,
    weight: f64,
}

fn cluster_samples(problem: &Problem, params: &Params) -> Vec<ClusterSample> {
    problem
        .samples
        .iter()
        .map(|sample| {
            let image = sample.image as usize;
            let context = problem.image_ctx(params, image);
            let exposure = context.exposure_scale;
            let xyz = looklab_color::Xyz::from_array(context.transform.mul_vec([
                sample.rgb[0] * context.wb_r * exposure,
                sample.rgb[1] * exposure,
                sample.rgb[2] * context.wb_b * exposure,
            ]));
            let input = LookInput::new(xyz);
            ClusterSample {
                image: sample.image,
                s: input.s,
                h: input.h_in,
                c: input.c_in,
                weight: sample.weight,
            }
        })
        .collect()
}

fn probe_cluster_count(
    samples: &[ClusterSample],
    xyz: looklab_color::Xyz,
    images: usize,
    token: usize,
) -> usize {
    let input = LookInput::new(xyz);
    let mut last = vec![usize::MAX; images];
    let mut count = 0usize;
    for sample in samples {
        if sample.weight <= 0.0 || (sample.s - input.s).abs() > CLUSTER_S {
            continue;
        }
        let mut delta = (sample.h - input.h_in).abs() % 360.0;
        if delta > 180.0 {
            delta = 360.0 - delta;
        }
        if delta > CLUSTER_HUE_DEG || (sample.c - input.c_in).abs() > CLUSTER_C {
            continue;
        }
        let image = sample.image as usize;
        if last[image] != token {
            last[image] = token;
            count += 1;
        }
    }
    count
}

/// Finite-sample correction on the sampling meat.
pub fn small_cluster_factor(clusters: usize) -> f64 {
    if clusters < 2 {
        return 0.0;
    }
    let g = clusters as f64;
    g / (g - 1.0)
}

pub fn small_cluster_band_factor(clusters: usize) -> looklab_model::file::BandFactor {
    if clusters < 2 {
        return Default::default();
    }
    looklab_model::file::BandFactor::new(
        student_t_95(clusters as f64 - 1.0) / 1.644_853_626_951_472_2,
    )
    .expect("Student t quantile is at least the normal quantile")
}

pub(crate) fn fit_covariance_state(clusters: usize) -> looklab_model::file::FitCovarianceState {
    if clusters < 2 {
        looklab_model::file::FitCovarianceState::SingleCluster
    } else {
        looklab_model::file::FitCovarianceState::Estimated
    }
}

pub(crate) fn response_cluster_factors(
    clusters: usize,
    correction: bool,
) -> (f64, looklab_model::file::BandFactor) {
    if !correction {
        return (1.0, Default::default());
    }
    (
        small_cluster_factor(clusters),
        small_cluster_band_factor(clusters),
    )
}

/// Exact for 1-5 dof; Cornish-Fisher above (Abramowitz & Stegun 26.7.5).
pub(crate) fn student_t_95(dof: f64) -> f64 {
    let degrees = dof.round() as u32;
    if (1..=5).contains(&degrees) {
        return [
            0.0,
            6.313_751_514_7,
            2.919_985_580_4,
            2.353_363_434_8,
            2.131_846_786_3,
            2.015_048_373_3,
        ][degrees as usize];
    }
    let z = 1.644_853_626_951_472_2;
    let v = dof.max(1.0);
    let z3 = z * z * z;
    let z5 = z3 * z * z;
    let z7 = z5 * z * z;
    z + (z3 + z) / (4.0 * v)
        + (5.0 * z5 + 16.0 * z3 + 3.0 * z) / (96.0 * v * v)
        + (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / (384.0 * v * v * v)
}

fn inverse_from_factor(l: &[f64], n: usize) -> Vec<f64> {
    let mut inverse = vec![0.0_f64; n * n];
    let full = n - n % 4;
    let mut columns = vec![0.0_f64; if full == 0 { n } else { 4 * n }];
    for j in (0..full).step_by(4) {
        columns.fill(0.0);
        for offset in 0..4 {
            columns[offset * n + j + offset] = 1.0;
        }
        let (a, rest) = columns.split_at_mut(n);
        let (b, rest) = rest.split_at_mut(n);
        let (c, d) = rest.split_at_mut(n);
        solve_four_in_place(l, [a, b, c, d]);
        for i in 0..n {
            for offset in 0..4 {
                inverse[i * n + j + offset] = columns[offset * n + i];
            }
        }
    }
    let column = &mut columns[..n];
    for j in full..n {
        column.fill(0.0);
        column[j] = 1.0;
        solve_in_place(l, n, column);
        for (i, value) in column.iter().enumerate() {
            inverse[i * n + j] = *value;
        }
    }
    inverse
}

pub(crate) struct ProjectedInverse {
    values: Vec<f64>,
    unknown: crate::fit::ExposureGauge,
}

impl std::ops::Deref for ProjectedInverse {
    type Target = [f64];

    fn deref(&self) -> &[f64] {
        &self.values
    }
}

impl ProjectedInverse {
    pub(crate) fn masked(
        &self,
        entries: impl Iterator<Item = (usize, [f64; 3])> + Clone,
    ) -> [bool; 3] {
        let mut masked = [false; 3];
        if self.unknown.rows.is_empty() {
            return masked;
        }
        let mut norm: [f64; 3] = [0.0; 3];
        for (_, derivative) in entries.clone() {
            for a in 0..3 {
                norm[a] += derivative[a] * derivative[a];
            }
        }
        for row in &self.unknown.rows {
            let mut along = [0.0; 3];
            for (slot, derivative) in entries.clone() {
                if let Ok(index) = row.binary_search_by_key(&slot, |entry| entry.0) {
                    for a in 0..3 {
                        along[a] += row[index].1 * derivative[a];
                    }
                }
            }
            for a in 0..3 {
                masked[a] |= along[a] * along[a] > 1e-18 * norm[a];
            }
        }
        masked
    }

    pub(crate) fn unknown_coordinate(&self, coordinate: usize) -> bool {
        self.unknown.rows.iter().any(|row| {
            row.binary_search_by_key(&coordinate, |entry| entry.0)
                .is_ok_and(|index| row[index].1.abs() > 1e-9)
        })
    }
}

fn null_directions(h: &[f64], n: usize) -> Result<crate::fit::ExposureGauge> {
    let scale: Vec<_> = (0..n).map(|i| h[i * n + i]).collect();
    if scale.iter().any(|&value| !value.is_finite() || value < 0.0) {
        return Err(FitError::UncertaintyFactorization);
    }
    let mut diagonal = scale.clone();
    let mut order: Vec<_> = (0..n).collect();
    let mut factor = vec![0.0; n * n];
    let tolerance = 64.0 * f64::EPSILON * n.max(1) as f64;
    let relative = |i: usize, diagonal: &[f64]| {
        if scale[i] == 0.0 {
            0.0
        } else {
            diagonal[i] / scale[i]
        }
    };
    let mut rank = 0;
    for k in 0..n {
        let pivot = (k..n)
            .max_by(|&i, &j| {
                relative(order[i], &diagonal).total_cmp(&relative(order[j], &diagonal))
            })
            .expect("remaining pivot");
        let p = order[pivot];
        if relative(p, &diagonal) <= tolerance {
            break;
        }
        order.swap(k, pivot);
        let root = libm::sqrt(diagonal[p]);
        factor[p * n + k] = root;
        for &q in &order[k + 1..] {
            let residual = h[q * n + p]
                - crate::solve::dot(&factor[q * n..q * n + k], &factor[p * n..p * n + k]);
            let value = residual / root;
            factor[q * n + k] = value;
            diagonal[q] -= value * value;
        }
        rank += 1;
    }
    for &i in &order[rank..] {
        for &j in &order[rank..] {
            let residual = h[i * n + j]
                - crate::solve::dot(&factor[i * n..i * n + rank], &factor[j * n..j * n + rank]);
            if !residual.is_finite()
                || residual.abs() > tolerance * libm::sqrt(scale[i]) * libm::sqrt(scale[j])
            {
                return Err(FitError::UncertaintyFactorization);
            }
        }
    }
    let mut rows = Vec::with_capacity(n - rank);
    let mut direction = vec![0.0; n];
    for &q in &order[rank..] {
        direction.fill(0.0);
        direction[q] = 1.0;
        for k in (0..rank).rev() {
            let p = order[k];
            let mut value = factor[q * n + k];
            for &j in &order[k + 1..rank] {
                value += factor[j * n + k] * direction[j];
            }
            direction[p] = -value / factor[p * n + k];
        }
        rows.push(
            direction
                .iter()
                .enumerate()
                .filter_map(|(i, &value)| (value != 0.0).then_some((i, value)))
                .collect(),
        );
    }
    crate::fit::ExposureGauge::new(rows, n).map_err(|_| FitError::UncertaintyFactorization)
}

fn augment_projection(h: &mut [f64], n: usize, gauge: &crate::fit::ExposureGauge) {
    if gauge.rows.is_empty() {
        return;
    }
    for row in h.chunks_exact_mut(n) {
        gauge.project(row);
    }
    let mut column = vec![0.0; n];
    for j in 0..n {
        for i in 0..n {
            column[i] = h[i * n + j];
        }
        gauge.project(&mut column);
        for i in 0..n {
            h[i * n + j] = column[i];
        }
    }
    for row in &gauge.rows {
        for &(i, left) in row {
            for &(j, right) in row {
                h[i * n + j] += left * right;
            }
        }
    }
}

pub(crate) fn projected_inverse(
    mut h: Vec<f64>,
    held: &[bool],
    rows: Vec<Vec<(usize, f64)>>,
) -> Result<ProjectedInverse> {
    let n = held.len();
    for (index, &held) in held.iter().enumerate() {
        if held {
            for other in 0..n {
                h[index * n + other] = 0.0;
                h[other * n + index] = 0.0;
            }
            h[index * n + index] = 1.0;
        }
    }
    let rows = rows
        .into_iter()
        .map(|mut row| {
            row.retain(|&(index, _)| !held[index]);
            row
        })
        .collect();
    let gauge =
        crate::fit::ExposureGauge::new(rows, n).map_err(|_| FitError::UncertaintyFactorization)?;
    // Factor P H P + (I-P). The added identity acts only outside the fitted subspace.
    augment_projection(&mut h, n, &gauge);
    let diagonal: Vec<_> = (0..n).map(|i| h[i * n + i]).collect();
    let factored = factor_in_place(&mut h, n);
    let tolerance = 64.0 * f64::EPSILON * n.max(1) as f64;
    let full_rank =
        factored && (0..n).all(|i| h[i * n + i] * h[i * n + i] > tolerance * diagonal[i]);
    let unknown = if full_rank {
        crate::fit::ExposureGauge::default()
    } else {
        for i in 0..n {
            h[i * n + i] = diagonal[i];
            for j in 0..i {
                h[i * n + j] = h[j * n + i];
            }
        }
        let unknown = null_directions(&h, n)?;
        if unknown.rows.is_empty() {
            return Err(FitError::UncertaintyFactorization);
        }
        augment_projection(&mut h, n, &unknown);
        if !factor_in_place(&mut h, n) {
            return Err(FitError::UncertaintyFactorization);
        }
        unknown
    };
    let mut inverse = inverse_from_factor(&h, n);
    for row in gauge.rows.iter().chain(&unknown.rows) {
        for &(i, left) in row {
            for &(j, right) in row {
                inverse[i * n + j] -= left * right;
            }
        }
    }
    for (index, &held) in held.iter().enumerate() {
        if held {
            inverse[index * n + index] = 0.0;
        }
    }
    Ok(ProjectedInverse {
        values: inverse,
        unknown,
    })
}

#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct JointProbeMoment {
    #[cfg_attr(feature = "replay", serde(default))]
    pub(crate) fit_covariance: looklab_model::file::FitCovarianceState,
    #[cfg_attr(feature = "replay", serde(default))]
    pub(crate) band_factor: looklab_model::file::BandFactor,
    #[cfg_attr(feature = "replay", serde(default))]
    pub(crate) sampling: [[f64; 4]; 4],
    pub(crate) covariance: [[f64; 3]; 3],
    pub(crate) clip_cross: [f64; 3],
    pub(crate) clip_variance: f64,
    pub(crate) bias: [f64; 3],
    pub(crate) clip_bias: f64,
    pub(crate) masked: [bool; 3],
    pub(crate) clip_unknown: bool,
}

fn transport_sampling(
    sampling: [[f64; 4]; 4],
    chain: looklab_color::Mat3,
    dk: [f64; 3],
) -> [[f64; 3]; 3] {
    let derivatives: [[f64; 4]; 3] =
        core::array::from_fn(|a| [chain.0[a][0], chain.0[a][1], chain.0[a][2], dk[a]]);
    core::array::from_fn(|a| {
        core::array::from_fn(|b| {
            let mut value = 0.0;
            for i in 0..4 {
                for j in 0..4 {
                    value += derivatives[a][i] * sampling[i][j] * derivatives[b][j];
                }
            }
            value
        })
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_joint_probes(
    problem: &Problem,
    params: &Params,
    look: &Look,
    mut prior_penalty: Vec<f64>,
    lambdas: &crate::types::StageLambdas,
    density: &Density,
    moments: &[JointProbeMoment],
    options: &FitOptions,
    previous: Option<&PreviousSupport>,
    origin_override: Option<Option<looklab_model::file::ExposureOriginSd>>,
    space: looklab_color::RgbSpace,
) -> Result<ProbeUncertainty> {
    let layout = &problem.layout;
    let n = layout.residual.start;
    for i in 0..n {
        prior_penalty[i * n + i] += crate::fit::look_identity_diagonal(layout, i).0;
    }
    let prior = if layout.identity_scale > 0.0 && factor_in_place(&mut prior_penalty, n) {
        Some((
            inverse_from_factor(&prior_penalty, n),
            ResidualPrior::new(lambdas.residual),
        ))
    } else {
        None
    };
    let probes = looklab_model::probes::v1();
    if moments.len() != probes.probes.len() {
        return Err(FitError::UncertaintySolve);
    }
    let previous = previous.filter(|state| {
        state.uncertainty_method == looklab_model::file::ProbeUncertaintyMethod::Joint
            && state.calibration_covariance.is_complete()
            && state.fit_covariance.is_complete()
    });
    let samples = cluster_samples(problem, params);
    let origin = origin_override.unwrap_or_else(|| {
        exposure_origin_sd(
            problem
                .images
                .iter()
                .enumerate()
                .filter(|(_, image)| {
                    image.intent == crate::types::ImageIntent::Native && image.has_likelihood_mass()
                })
                .map(|(index, image)| {
                    (
                        image.capture_key,
                        params.image(index)[0] - image.exposure_hint,
                    )
                }),
            options.exposure_prior_sd,
        )
    });
    let mut estimates = Vec::with_capacity(moments.len());
    let mut jac = Jac::default();
    let clip_k = params.clip_k();
    for (index, (probe, moment)) in probes.probes.iter().zip(moments).enumerate() {
        let pre = evaluate_probe(look, layout, probe.xyz, &mut jac);
        for derivative in &mut jac.derivs {
            for value in derivative {
                if !value.is_finite() {
                    *value = 0.0;
                }
            }
        }
        let input = LookInput::new(probe.xyz);
        let prior_covariance = prior.as_ref().map(|(inverse, residual)| {
            let mut covariance = [[0.0; 3]; 3];
            let mut residual_jacobian = [[0.0; 3]; 3];
            for (&left, a) in jac.cols.iter().zip(&jac.derivs) {
                let i = left as usize;
                if i >= n {
                    if layout.residual.contains(&i) {
                        let channel = (i - n) % 3;
                        for k in 0..3 {
                            residual_jacobian[channel][k] += a[k];
                        }
                    }
                    continue;
                }
                for (&right, b) in jac.cols.iter().zip(&jac.derivs) {
                    let j = right as usize;
                    if j < n {
                        for k in 0..3 {
                            for l in 0..3 {
                                covariance[k][l] += inverse[i * n + j] * a[k] * b[l];
                            }
                        }
                    }
                }
            }
            let variance = residual.variance(&input);
            for k in 0..3 {
                for l in 0..3 {
                    covariance[k][l] += variance
                        * residual_jacobian
                            .iter()
                            .map(|column| column[k] * column[l])
                            .sum::<f64>();
                }
            }
            covariance
        });
        let chain = crate::predict::clip_jacobian(pre, space, clip_k);
        let dk = crate::predict::clip_k_gradient(pre, space, clip_k);
        let mut covariance = moment.covariance;
        let mut post_covariance = [[0.0; 3]; 3];
        let mut sampling_covariance = looklab_model::file::ProbeSamplingCovariance {
            pre: core::array::from_fn(|a| core::array::from_fn(|b| moment.sampling[a][b])),
            post: transport_sampling(moment.sampling, chain, dk),
        };
        let mut bias = chain.mul_vec(moment.bias);
        for a in 0..3 {
            bias[a] += dk[a] * moment.clip_bias;
            for b in 0..3 {
                for c in 0..3 {
                    for d in 0..3 {
                        post_covariance[a][b] += chain.0[a][c] * covariance[c][d] * chain.0[b][d];
                    }
                    post_covariance[a][b] += chain.0[a][c] * moment.clip_cross[c] * dk[b]
                        + dk[a] * moment.clip_cross[c] * chain.0[b][c];
                }
                post_covariance[a][b] += dk[a] * dk[b] * moment.clip_variance;
            }
        }
        let mut withheld = false;
        for a in 0..3 {
            if moment.masked[a] {
                covariance[a][a] = UNKNOWN_VARIANCE;
                withheld = true;
            }
            if moment.masked[a] || (moment.clip_unknown && dk[a] != 0.0) {
                post_covariance[a][a] = UNKNOWN_VARIANCE;
                withheld = true;
            }
        }
        if !post_covariance
            .iter()
            .flatten()
            .chain(&bias)
            .all(|value| value.is_finite())
        {
            post_covariance = covariance;
            sampling_covariance.post = sampling_covariance.pre;
            bias = moment.bias;
            withheld = true;
        }
        let partly_clipped = crate::predict::partly_clipped(pre, space, clip_k);
        if partly_clipped {
            post_covariance = UNKNOWN_POST_COVARIANCE;
            sampling_covariance.post = [[0.0; 3]; 3];
            withheld = true;
        }
        let sigma = |covariance: [[f64; 3]; 3]| {
            libm::sqrt((covariance[0][0] + covariance[1][1] + covariance[2][2]).max(0.0))
        };
        let sigma_de = sigma(covariance);
        let post_sigma_de = sigma(post_covariance);
        let bias_de = libm::sqrt(crate::solve::dot(&bias, &bias).max(0.0));
        let post_ucs = crate::predict::post_clip(look, probe.xyz, space, clip_k);
        let post_ucs = if post_ucs.to_array().iter().all(|value| value.is_finite()) {
            post_ucs
        } else {
            looklab_model::output_encode_clip(pre, space, clip_k)
        };
        let local_density = density.at(input.s, input.h_in, input.c_in);
        let clusters = probe_cluster_count(&samples, probe.xyz, problem.images.len(), index);
        let mut flags = mark_support(
            moment
                .band_factor
                .sigma(post_sigma_de, &sampling_covariance.post),
            bias_de,
            local_density,
            clusters,
            density.floor,
            previous
                .and_then(|state| state.sigma.get(index))
                .copied()
                .unwrap_or(false),
            previous
                .and_then(|state| state.bias.get(index))
                .copied()
                .unwrap_or(false),
            options,
        );
        flags.sigma &= !withheld && moment.fit_covariance.is_complete();
        if !pre
            .to_array()
            .iter()
            .chain(covariance.iter().flatten())
            .chain(post_covariance.iter().flatten())
            .chain(&[sigma_de, post_sigma_de, bias_de])
            .all(|value| value.is_finite())
        {
            return Err(FitError::NonFiniteProbeEstimate {
                probe: probe.id.clone(),
            });
        }
        estimates.push(ProbeEstimate {
            uncertainty_method: looklab_model::file::ProbeUncertaintyMethod::Joint,
            calibration_covariance: looklab_model::file::CalibrationCovarianceState::Complete,
            fit_covariance: moment.fit_covariance,
            band_factor: moment.band_factor,
            sampling_covariance,
            post_covariance_state: if partly_clipped {
                looklab_model::file::PostCovarianceState::PartlyClipped
            } else {
                Default::default()
            },
            id_hint: index,
            ucs: pre,
            covariance,
            prior_covariance,
            sigma_de,
            post_ucs,
            post_covariance,
            model_error: Default::default(),
            post_sigma_de,
            bias_de,
            pre_clip_reliable: !withheld && crate::predict::pre_clip_identified(pre, space, clip_k),
            gamut_edge: probe.id.as_str().split('-').nth(2) == Some("80"),
            density: local_density,
            supported_sigma: flags.sigma,
            supported_density: flags.density,
            supported_clusters: flags.clusters,
            supported_bias: flags.bias,
            supported_evidence: false,
            supported: flags.all(),
            support_withheld: withheld,
            clusters,
        });
    }
    let supported_fraction = estimates.iter().filter(|probe| probe.supported).count() as f64
        / estimates.len().max(1) as f64;
    Ok(ProbeUncertainty {
        exposure_origin_sd: origin,
        probes: estimates,
        ids: probes.probes.iter().map(|probe| probe.id.clone()).collect(),
        supported_fraction,
    })
}

fn prior_diagonal(options: &FitOptions, problem: &Problem) -> Vec<f64> {
    let layout = &problem.layout;
    let mut diagonal = vec![0.0_f64; layout.total];
    let exposure = 1.0 / (options.exposure_prior_sd * options.exposure_prior_sd);
    let wb = 1.0 / (options.capture_wb_prior_sd.0 * options.capture_wb_prior_sd.0);
    for index in 0..problem.images.len() {
        let range = layout.image(index);
        diagonal[range.start] = exposure;
        diagonal[range.start + 1] = wb;
        diagonal[range.start + 2] = wb;
    }
    let mode = 1.0 / (options.exposure_mode_prior_sd * options.exposure_mode_prior_sd);
    for index in 0..problem.modes.len() {
        diagonal[layout.mode_of(index)] = mode;
    }
    diagonal[layout.clip] = 1.0 / (options.clip_prior.1 * options.clip_prior.1);
    for index in layout.response.clone() {
        diagonal[index] = RESPONSE_PRIOR_PRECISION;
    }
    diagonal
}

/// Spans can contain zero-valued interior columns.
struct PenaltySpans {
    /// `(first, end)` per row; `first == end` for an all-zero row.
    rows: Vec<(u32, u32)>,
}

impl PenaltySpans {
    fn new(matrix: &[f64], n: usize) -> Self {
        let mut rows = Vec::with_capacity(n);
        for i in 0..n {
            let row = &matrix[i * n..(i + 1) * n];
            let first = row.iter().position(|value| *value != 0.0);
            let last = row.iter().rposition(|value| *value != 0.0);
            rows.push(match (first, last) {
                (Some(first), Some(last)) => (first as u32, last as u32 + 1),
                _ => (0, 0),
            });
        }
        Self { rows }
    }
}

/// The unweighted path-graph Laplacian has the DCT-II eigenvectors and
/// eigenvalues 2(1 - cos(πk/N)): Strang, SIAM Review 41(1), 1999, pp. 135–147.
/// The grid precision is the Kronecker sum of three such Laplacians with a ridge.
struct ResidualPrior {
    basis: [[f64; RESIDUAL_GRID]; RESIDUAL_GRID],
    variances: Vec<f64>,
}

impl ResidualPrior {
    fn new(lambda: f64) -> Self {
        let n = RESIDUAL_GRID as f64;
        let basis = core::array::from_fn(|k| {
            let normal = if k == 0 {
                (1.0 / n).sqrt()
            } else {
                (2.0 / n).sqrt()
            };
            core::array::from_fn(|i| {
                normal * libm::cos(core::f64::consts::PI * k as f64 * (i as f64 + 0.5) / n)
            })
        });
        let eigenvalues: [f64; RESIDUAL_GRID] =
            core::array::from_fn(|k| 2.0 * (1.0 - libm::cos(core::f64::consts::PI * k as f64 / n)));
        let identity = crate::fit::identity_weight(crate::layout::BlockKind::Residual);
        let mut variances = Vec::with_capacity(RESIDUAL_GRID.pow(3));
        for x in eigenvalues {
            for y in eigenvalues {
                for z in eigenvalues {
                    variances.push(1.0 / (identity + 2.0 * lambda * (0.01 + x + y + z)));
                }
            }
        }
        Self { basis, variances }
    }

    fn variance(&self, input: &LookInput) -> f64 {
        let mut weights = [[0.0; RESIDUAL_GRID]; 3];
        for (&node, &weight) in input.residual.indices.iter().zip(&input.residual.weights) {
            weights[0][node / (RESIDUAL_GRID * RESIDUAL_GRID)] += weight;
            weights[1][node / RESIDUAL_GRID % RESIDUAL_GRID] += weight;
            weights[2][node % RESIDUAL_GRID] += weight;
        }
        let powers = weights.map(|axis| {
            self.basis.map(|mode| {
                let projection: f64 = axis.iter().zip(mode).map(|(w, b)| w * b).sum();
                projection * projection
            })
        });
        let mut variance = 0.0;
        let mut index = 0;
        for x in powers[0] {
            for y in powers[1] {
                for z in powers[2] {
                    variance += x * y * z * self.variances[index];
                    index += 1;
                }
            }
        }
        variance
    }
}

pub(crate) fn exposure_origin_sd(
    captures: impl IntoIterator<Item = (Option<crate::types::CaptureKey>, f64)>,
    prior_sd: f64,
) -> Option<looklab_model::file::ExposureOriginSd> {
    let mut groups = std::collections::BTreeMap::new();
    let mut values = Vec::new();
    for (group, value) in captures {
        if let Some(group) = group {
            let (sum, count) = groups.entry(group).or_insert((0.0, 0usize));
            *sum += value;
            *count += 1;
        } else {
            values.push(value);
        }
    }
    values.extend(groups.values().map(|(sum, count)| sum / *count as f64));
    let sd = if values.len() < 2 {
        prior_sd
    } else {
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        libm::sqrt(
            values
                .iter()
                .map(|value| (value - mean) * (value - mean))
                .sum::<f64>()
                / (values.len() - 1) as f64,
        )
    };
    looklab_model::file::ExposureOriginSd::checked(sd / libm::sqrt(values.len().max(1) as f64))
}

pub(crate) fn scalar_gauge_rows(problem: &Problem, block: &BlockAcc) -> Vec<Vec<(usize, f64)>> {
    crate::fit::exposure_rows(problem, true, |mode| {
        block.local[problem.layout.mode_of(mode)] != u32::MAX
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_uncertainty(
    problem: &Problem,
    params: &Params,
    look: &Look,
    gauge_rows: Vec<Vec<(usize, f64)>>,
    block: &mut BlockAcc,
    penalty: &[f64],
    hessian_scale: f64,
    lambdas: &crate::types::StageLambdas,
    per_image_gradient: &[Vec<f64>],
    density: &Density,
    options: &FitOptions,
    previous: Option<&PreviousSupport>,
    origin_override: Option<Option<looklab_model::file::ExposureOriginSd>>,
    reference_space: Option<looklab_color::RgbSpace>,
) -> Result<ProbeUncertainty> {
    let layout = &problem.layout;
    let priors = prior_diagonal(options, problem);
    let n = block.len();
    let mut h = core::mem::take(&mut block.spd_hessian);
    for value in &mut h {
        *value *= hessian_scale;
    }
    for entry in 0..n * n {
        h[entry] += penalty[entry];
    }
    for (local, global) in block.params.iter().enumerate() {
        h[local * n + local] += crate::fit::look_identity_diagonal(layout, *global).0;
    }
    for (local, global) in block.params.iter().enumerate() {
        h[local * n + local] += priors[*global];
    }
    // The pre-clip prediction depends on θ, not the image nuisances or clip parameter.
    let look_locals: Vec<_> = block
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, &global)| (global < layout.residual.start).then_some(i))
        .collect();
    let prior_n = look_locals.len();
    let mut prior_local = vec![usize::MAX; n];
    for (i, &local) in look_locals.iter().enumerate() {
        prior_local[local] = i;
    }
    let prior_inverse = if layout.identity_scale > 0.0 {
        let mut precision = vec![0.0; prior_n * prior_n];
        for (i, &local) in look_locals.iter().enumerate() {
            for (j, &other) in look_locals.iter().enumerate() {
                precision[i * prior_n + j] = penalty[local * n + other];
            }
            precision[i * prior_n + i] +=
                crate::fit::look_identity_diagonal(layout, block.params[local]).0;
        }
        factor_in_place(&mut precision, prior_n).then(|| inverse_from_factor(&precision, prior_n))
    } else {
        None
    };
    let residual_prior_exact = prior_inverse
        .as_ref()
        .map(|_| ResidualPrior::new(lambdas.residual));
    // The posterior of a coordinate on its bound is one-sided; it is held at the bound, so
    // its row and column leave the Laplace covariance.
    let held: Vec<bool> = block
        .params
        .iter()
        .map(|&global| {
            layout.bound(global).is_some_and(|bound| {
                let value = params.theta[global];
                value <= bound.lower || value >= bound.upper
            })
        })
        .collect();
    let rows = gauge_rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .filter_map(|(global, weight)| {
                    let local = block.local[global] as usize;
                    (local < n && !held[local]).then_some((local, weight))
                })
                .collect()
        })
        .collect();
    let inverse = projected_inverse(h, &held, rows)?;
    let residual_start = layout.residual.start;
    let clip_local = block
        .params
        .iter()
        .position(|global| *global == layout.clip);
    let z_clip = clip_local.map(|local| {
        let mut column = vec![0.0_f64; layout.total];
        for i in 0..n {
            column[block.params[i]] = inverse[i * n + local];
        }
        column
    });
    let add_quadratic_priors = |out: &mut [f64], z: &[f64]| {
        for i in 0..n {
            let global = block.params[i];
            out[i] += priors[global] * z[global];
            for j in 0..n {
                out[i] += penalty[i * n + j] * z[block.params[j]];
            }
        }
    };
    let apply_prior = |z: &[f64]| -> Vec<f64> {
        let mut out = crate::fit::identity_apply(layout, block, z);
        add_quadratic_priors(&mut out, z);
        out
    };
    let apply_prior_gradient = |z: &[f64]| -> Vec<f64> {
        let mut out = crate::fit::identity_gradient(layout, block, z);
        add_quadratic_priors(&mut out, z);
        let mut center = |global: usize, mean: f64| {
            let local = block.local[global] as usize;
            if local < n {
                out[local] -= priors[global] * mean;
            }
        };
        for (index, image) in problem.images.iter().enumerate() {
            center(layout.image(index).start, image.exposure_hint);
        }
        for (index, nominal) in problem.nominal_mode_offsets.iter().enumerate() {
            center(layout.mode_of(index), nominal.ev());
        }
        center(layout.clip, options.clip_prior.0);
        out
    };
    let penalty_spans = options.prior_floor.then(|| PenaltySpans::new(penalty, n));
    let apply_prior_many = |spans: &PenaltySpans, z: [&[f64]; 3]| -> [Vec<f64>; 3] {
        let mut out: [Vec<f64>; 3] =
            core::array::from_fn(|channel| crate::fit::identity_apply(layout, block, z[channel]));
        for i in 0..n {
            let global = block.params[i];
            for channel in 0..3 {
                out[channel][i] += priors[global] * z[channel][global];
            }
            let (first, end) = spans.rows[i];
            for j in first as usize..end as usize {
                let weight = penalty[i * n + j];
                if weight != 0.0 {
                    let source = block.params[j];
                    for channel in 0..3 {
                        out[channel][i] += weight * z[channel][source];
                    }
                }
            }
        }
        out
    };
    // `∇(P_prior + B)` at θ̂ over the block coordinates.
    let mut bias_gradient = apply_prior_gradient(&params.theta);
    for (value, barrier) in bias_gradient.iter_mut().zip(&block.barrier_gradient) {
        *value += barrier;
    }
    let applied_k = z_clip.as_ref().map(|column| apply_prior(column));

    let space = reference_space.unwrap_or_else(|| {
        problem
            .images
            .first()
            .map_or(looklab_color::RgbSpace::Srgb, |image| image.space)
    });
    let probes = looklab_model::probes::v1();
    let cluster_samples = cluster_samples(problem, params);
    let mut jac = Jac::default();
    let mut estimates = Vec::with_capacity(probes.probes.len());
    let mut supported = 0usize;
    let mut z_columns: [Vec<f64>; 3] = core::array::from_fn(|_| vec![0.0_f64; layout.total]);
    let mut entries: Vec<(usize, usize)> = Vec::with_capacity(320);
    let support = &block.params;
    let native = || {
        problem.images.iter().enumerate().filter(|(_, image)| {
            image.intent == crate::types::ImageIntent::Native && image.has_likelihood_mass()
        })
    };
    let origin_sd = origin_override.unwrap_or_else(|| {
        exposure_origin_sd(
            native().map(|(index, image)| {
                (
                    image.capture_key,
                    params.image(index)[0] - image.exposure_hint,
                )
            }),
            options.exposure_prior_sd,
        )
    });
    let origin_variance = origin_sd.map_or(0.0, |sd| sd.get() * sd.get());
    let trace = std::env::var_os("LOOKLAB_SIGMA_TRACE").is_some();
    let mut origin_trace = 0.0;
    let mut fit_trace = 0.0;

    for probe in &probes.probes {
        let (pre, origin_slope) = if trace {
            evaluate_probe_with_exposure(look, layout, probe.xyz, &mut jac)
        } else {
            (evaluate_probe(look, layout, probe.xyz, &mut jac), [0.0; 3])
        };
        let mut masked = [false; 3];
        let degraded = if jac
            .derivs
            .iter()
            .all(|deriv| deriv.iter().all(|value| value.is_finite()))
        {
            false
        } else {
            for deriv in &mut jac.derivs {
                for (channel, value) in deriv.iter_mut().enumerate() {
                    if !value.is_finite() {
                        *value = 0.0;
                        masked[channel] = true;
                    }
                }
            }
            true
        };
        entries.clear();
        for (deriv, column) in jac.cols.iter().enumerate() {
            let local = block.local[*column as usize];
            if local != u32::MAX {
                entries.push((local as usize, deriv));
            }
        }
        let singular = masked;
        let unknown = inverse.masked(
            entries
                .iter()
                .map(|&(local, deriv)| (local, jac.derivs[deriv])),
        );
        for channel in 0..3 {
            masked[channel] |= unknown[channel];
        }
        let prior_covariance = prior_inverse.as_ref().map(|prior_inverse| {
            let mut covariance = [[0.0; 3]; 3];
            for &(local, deriv) in &entries {
                let i = prior_local[local];
                if i == usize::MAX {
                    continue;
                }
                for &(other, other_deriv) in &entries {
                    let j = prior_local[other];
                    if j == usize::MAX {
                        continue;
                    }
                    let weight = prior_inverse[i * prior_n + j];
                    for a in 0..3 {
                        for b in 0..3 {
                            covariance[a][b] +=
                                weight * jac.derivs[deriv][a] * jac.derivs[other_deriv][b];
                        }
                    }
                }
            }
            let mut residual_jacobian = [[0.0; 3]; 3];
            for (&column, derivative) in jac.cols.iter().zip(&jac.derivs) {
                let column = column as usize;
                if layout.residual.contains(&column) {
                    let channel = (column - residual_start) % 3;
                    for a in 0..3 {
                        residual_jacobian[channel][a] += derivative[a];
                    }
                }
            }
            let input = LookInput::new(probe.xyz);
            let variance = residual_prior_exact
                .as_ref()
                .expect("prior precision present")
                .variance(&input);
            for a in 0..3 {
                for b in 0..3 {
                    covariance[a][b] += variance
                        * residual_jacobian
                            .iter()
                            .map(|column| column[a] * column[b])
                            .sum::<f64>();
                }
            }
            covariance
        });
        for i in 0..n {
            let row = &inverse[i * n..i * n + n];
            let mut sums = [0.0_f64; 3];
            for &(local, deriv) in &entries {
                let inverse_value = row[local];
                let derivative = jac.derivs[deriv];
                for channel in 0..3 {
                    sums[channel] += inverse_value * derivative[channel];
                }
            }
            let global = block.params[i];
            for channel in 0..3 {
                z_columns[channel][global] = sums[channel];
            }
        }

        let mut meat = [[0.0_f64; 3]; 3];
        for gradient in per_image_gradient {
            let mut scores = [0.0_f64; 3];
            for (channel, z) in z_columns.iter().enumerate() {
                let mut sum = 0.0;
                for index in support {
                    sum += gradient[*index] * z[*index];
                }
                scores[channel] = sum;
            }
            for a in 0..3 {
                for b in 0..3 {
                    meat[a][b] += scores[a] * scores[b];
                }
            }
        }
        let fit_covariance = fit_covariance_state(problem.active_images);
        let factor = if options.sandwich_correction || !fit_covariance.is_complete() {
            small_cluster_factor(problem.active_images)
        } else {
            1.0
        };
        let band_factor = if options.sandwich_correction {
            small_cluster_band_factor(problem.active_images)
        } else {
            Default::default()
        };
        let mut sampling = [[0.0; 4]; 4];
        for a in 0..3 {
            for b in 0..3 {
                sampling[a][b] = factor * meat[a][b];
            }
        }

        // `H^-1 (factor * M + L_prior) H^-1`: the meat uses z, the prior term is z' L z.
        let mut prior_cov = [[0.0_f64; 3]; 3];
        if let Some(spans) = &penalty_spans {
            let applied = apply_prior_many(spans, [&z_columns[0], &z_columns[1], &z_columns[2]]);
            for c in 0..3 {
                for d in 0..3 {
                    for (local, global) in block.params.iter().enumerate() {
                        prior_cov[c][d] += z_columns[c][*global] * applied[d][local];
                    }
                }
            }
        }
        let mut covariance = [[0.0_f64; 3]; 3];
        if trace {
            for a in 0..3 {
                if origin_slope[a].is_finite() {
                    origin_trace += origin_variance * origin_slope[a] * origin_slope[a];
                }
                fit_trace += factor * meat[a][a] + prior_cov[a][a];
            }
        }
        for a in 0..3 {
            for b in 0..3 {
                covariance[a][b] = factor * meat[a][b] + prior_cov[a][b];
            }
        }
        let mut sigma_de = (covariance[0][0] + covariance[1][1] + covariance[2][2])
            .max(0.0)
            .sqrt();
        let mut bias_pre = [0.0_f64; 3];
        for (local, global) in block.params.iter().enumerate() {
            let value = bias_gradient[local];
            if value != 0.0 {
                for channel in 0..3 {
                    bias_pre[channel] += z_columns[channel][*global] * value;
                }
            }
        }
        let mut kk = 0.0_f64;
        let mut cross = [0.0_f64; 3];
        let mut k_bias = 0.0_f64;
        if let Some(column) = &z_clip {
            let mut ks = vec![0.0_f64; per_image_gradient.len()];
            for (image, gradient) in per_image_gradient.iter().enumerate() {
                ks[image] = support
                    .iter()
                    .map(|index| gradient[*index] * column[*index])
                    .sum();
            }
            kk += factor * ks.iter().map(|value| value * value).sum::<f64>();
            for (image, gradient) in per_image_gradient.iter().enumerate() {
                for (channel, z) in z_columns.iter().enumerate() {
                    let score: f64 = support
                        .iter()
                        .map(|index| gradient[*index] * z[*index])
                        .sum();
                    cross[channel] += factor * score * ks[image];
                }
            }
            sampling[3][3] = kk;
            for a in 0..3 {
                sampling[a][3] = cross[a];
                sampling[3][a] = cross[a];
            }
            for (local, global) in block.params.iter().enumerate() {
                k_bias += column[*global] * bias_gradient[local];
            }
            if options.prior_floor {
                let applied_k = applied_k.as_ref().expect("clip column present");
                for (local, global) in block.params.iter().enumerate() {
                    kk += column[*global] * applied_k[local];
                    for channel in 0..3 {
                        cross[channel] += z_columns[channel][*global] * applied_k[local];
                    }
                }
            }
        }
        let chain = crate::predict::clip_jacobian(pre, space, params.clip_k());
        let dk = crate::predict::clip_k_gradient(pre, space, params.clip_k());
        let mut post_covariance = [[0.0_f64; 3]; 3];
        let mut bias_post = [0.0_f64; 3];
        let mut sampling_covariance = looklab_model::file::ProbeSamplingCovariance {
            pre: core::array::from_fn(|a| core::array::from_fn(|b| sampling[a][b])),
            post: transport_sampling(sampling, chain, dk),
        };
        for c in 0..3 {
            for d in 0..3 {
                let mut sum = 0.0;
                for a in 0..3 {
                    for b in 0..3 {
                        sum += chain.0[c][a] * covariance[a][b] * chain.0[d][b];
                    }
                }
                let left: f64 = (0..3).map(|a| chain.0[c][a] * cross[a]).sum();
                let right: f64 = (0..3).map(|b| cross[b] * chain.0[d][b]).sum();
                sum += left * dk[d] + dk[c] * right + dk[c] * dk[d] * kk;
                post_covariance[c][d] = sum;
            }
            let mut sum = 0.0;
            for a in 0..3 {
                sum += chain.0[c][a] * bias_pre[a];
            }
            bias_post[c] = sum + dk[c] * k_bias;
        }
        #[cfg(all(test, feature = "long-tests"))]
        record_prior_bias(
            probe,
            || {
                let contract = |z: &[f64]| {
                    block
                        .params
                        .iter()
                        .zip(&block.barrier_gradient)
                        .map(|(&global, &gradient)| z[global] * gradient)
                        .sum::<f64>()
                };
                let pre = core::array::from_fn(|channel| contract(&z_columns[channel]));
                let clip = z_clip.as_ref().map_or(0.0, |z| contract(z));
                let post = chain.mul_vec(pre);
                core::array::from_fn(|channel| post[channel] + dk[channel] * clip)
            },
            |barrier| {
                let wall_shift = |gradient: &[f64]| {
                    block
                        .params
                        .iter()
                        .zip(gradient)
                        .map(|(&global, &value)| {
                            let z: f64 = (0..3)
                                .map(|channel| chain.0[0][channel] * z_columns[channel][global])
                                .sum::<f64>()
                                + dk[0] * z_clip.as_ref().map_or(0.0, |z| z[global]);
                            z * value
                        })
                        .sum()
                };
                let mut tone_identity = 0.0;
                let mut tone_smoothness = 0.0;
                for (local, &global) in block.params.iter().enumerate() {
                    if global != layout.tone_c0 && !layout.tone_beta.contains(&global) {
                        continue;
                    }
                    let z: f64 = (0..3)
                        .map(|channel| chain.0[0][channel] * z_columns[channel][global])
                        .sum::<f64>()
                        + dk[0] * z_clip.as_ref().map_or(0.0, |z| z[global]);
                    let (precision, mean) = crate::fit::look_identity_diagonal(layout, global);
                    tone_identity += z * precision * (params.theta[global] - mean);
                    tone_smoothness += z * block
                        .params
                        .iter()
                        .enumerate()
                        .map(|(j, &g)| penalty[local * n + j] * params.theta[g])
                        .sum::<f64>();
                }
                let total = bias_post[0];
                GrayPriorShift {
                    tone_identity,
                    tone_smoothness,
                    other: total - tone_identity - tone_smoothness - barrier,
                    barrier,
                    barrier_toe: wall_shift(&block.toe_gradient),
                    barrier_upper: wall_shift(&block.upper_gradient),
                    total,
                }
            },
        );
        let post_unknown = inverse.masked(
            entries
                .iter()
                .map(|&(local, deriv)| (local, chain.mul_vec(jac.derivs[deriv])))
                .chain(clip_local.map(|local| (local, dk))),
        );
        let degraded = degraded
            || masked.into_iter().any(|masked| masked)
            || post_unknown.into_iter().any(|masked| masked);
        if degraded {
            for channel in 0..3 {
                if masked[channel] {
                    covariance[channel][channel] = UNKNOWN_VARIANCE;
                }
                if singular[channel] || post_unknown[channel] {
                    post_covariance[channel][channel] = UNKNOWN_VARIANCE;
                }
            }
            sigma_de =
                libm::sqrt((covariance[0][0] + covariance[1][1] + covariance[2][2]).max(0.0));
        }
        let mut post_sigma_de =
            (post_covariance[0][0] + post_covariance[1][1] + post_covariance[2][2])
                .max(0.0)
                .sqrt();
        let mut bias_de = (bias_post[0] * bias_post[0]
            + bias_post[1] * bias_post[1]
            + bias_post[2] * bias_post[2])
            .max(0.0)
            .sqrt();
        let clip_reliable = crate::predict::pre_clip_identified(pre, space, params.clip_k());
        let mut clip_fallback = false;
        if !post_covariance
            .iter()
            .flatten()
            .all(|value| value.is_finite())
            || !post_sigma_de.is_finite()
            || !bias_post.iter().all(|value| value.is_finite())
            || !bias_de.is_finite()
        {
            post_covariance = covariance;
            post_sigma_de = sigma_de;
            sampling_covariance.post = sampling_covariance.pre;
            bias_de =
                (bias_pre[0] * bias_pre[0] + bias_pre[1] * bias_pre[1] + bias_pre[2] * bias_pre[2])
                    .max(0.0)
                    .sqrt();
            clip_fallback = true;
        }
        let partly_clipped = crate::predict::partly_clipped(pre, space, params.clip_k());
        if partly_clipped {
            post_covariance = UNKNOWN_POST_COVARIANCE;
            post_sigma_de = (3.0 * UNKNOWN_VARIANCE).sqrt();
            sampling_covariance.post = [[0.0; 3]; 3];
        }
        let post_ucs = crate::predict::post_clip(look, probe.xyz, space, params.clip_k());
        let post_ucs = if post_ucs.to_array().iter().all(|value| value.is_finite()) {
            post_ucs
        } else {
            looklab_model::output_encode_clip(pre, space, params.clip_k())
        };
        let clusters = probe_cluster_count(
            &cluster_samples,
            probe.xyz,
            problem.images.len(),
            estimates.len(),
        );
        if trace
            && matches!(
                probes.probes[estimates.len()].id.as_str(),
                "chart-red-s+1" | "chart-yellow-green-s+2"
            )
        {
            let mut rows = Vec::new();
            for (image, gradient) in per_image_gradient.iter().enumerate() {
                let mut score = [0.0_f64; 3];
                for (channel, z) in z_columns.iter().enumerate() {
                    let mut sum = 0.0;
                    for index in support {
                        sum += gradient[*index] * z[*index];
                    }
                    score[channel] = sum;
                }
                let norm = (score[0] * score[0] + score[1] * score[1] + score[2] * score[2]).sqrt();
                let gnorm = gradient.iter().map(|v| v * v).sum::<f64>().sqrt();
                rows.push((norm, gnorm, problem.images[image].contributor, image));
            }
            rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            eprintln!(
                "{} base sigma {sigma_de:.3} z {:.4} top scores {:?}",
                probes.probes[estimates.len()].id.as_str(),
                z_columns[0].iter().map(|v| v.abs()).fold(0.0, f64::max),
                rows.iter()
                    .take(6)
                    .map(|(score, g, c, i)| format!("img{i} c{c} |s|{score:.3} |g|{g:.2}"))
                    .collect::<Vec<_>>()
            );
        }
        let input = LookInput::new(probe.xyz);
        let local_density = density.at(input.s, input.h_in, input.c_in);
        let previous = previous.filter(|state| {
            state.uncertainty_method == looklab_model::file::ProbeUncertaintyMethod::Joint
                && state.calibration_covariance.is_complete()
                && state.fit_covariance.is_complete()
        });
        let previous_sigma = previous
            .and_then(|state| state.sigma.get(estimates.len()).copied())
            .unwrap_or(false);
        let previous_bias = previous
            .and_then(|state| state.bias.get(estimates.len()).copied())
            .unwrap_or(false);
        let mut flags = mark_support(
            band_factor.sigma(post_sigma_de, &sampling_covariance.post),
            bias_de,
            local_density,
            clusters,
            density.floor,
            previous_sigma,
            previous_bias,
            options,
        );
        let withheld = degraded || clip_fallback || partly_clipped;
        if withheld || !fit_covariance.is_complete() {
            flags.sigma = false;
        }
        if !pre.to_array().iter().all(|value| value.is_finite())
            || !covariance.iter().flatten().all(|value| value.is_finite())
            || !post_covariance
                .iter()
                .flatten()
                .all(|value| value.is_finite())
            || !sigma_de.is_finite()
            || !post_sigma_de.is_finite()
            || !bias_de.is_finite()
        {
            return Err(FitError::NonFiniteProbeEstimate {
                probe: probes.probes[estimates.len()].id.clone(),
            });
        }
        if flags.all() {
            supported += 1;
        }
        estimates.push(ProbeEstimate {
            uncertainty_method: looklab_model::file::ProbeUncertaintyMethod::Joint,
            calibration_covariance: looklab_model::file::CalibrationCovarianceState::Complete,
            fit_covariance,
            band_factor,
            sampling_covariance,
            post_covariance_state: if partly_clipped {
                looklab_model::file::PostCovarianceState::PartlyClipped
            } else {
                Default::default()
            },
            id_hint: estimates.len(),
            ucs: pre,
            covariance,
            prior_covariance,
            sigma_de,
            post_ucs,
            post_covariance,
            model_error: Default::default(),
            post_sigma_de,
            bias_de,
            pre_clip_reliable: !withheld && clip_reliable,
            gamut_edge: probe.id.as_str().split('-').nth(2) == Some("80"),
            density: local_density,
            supported_sigma: flags.sigma,
            supported_density: flags.density,
            supported_clusters: flags.clusters,
            supported_bias: flags.bias,
            supported_evidence: false,
            supported: flags.all(),
            support_withheld: withheld,
            clusters,
        });
    }
    if trace {
        eprintln!("probe covariance traces fit={fit_trace:.6} origin={origin_trace:.6}");
    }
    let ids = probes
        .probes
        .iter()
        .map(|probe| probe.id.clone())
        .collect::<Vec<_>>();
    let fraction = supported as f64 / estimates.len().max(1) as f64;
    Ok(ProbeUncertainty {
        exposure_origin_sd: origin_sd,
        probes: estimates,
        ids,
        supported_fraction: fraction,
    })
}

/// Clears support on probes whose covariance is a finite fallback.
pub(crate) fn unsupport_unreliable(probes: &mut ProbeUncertainty) {
    let mut supported = 0usize;
    for probe in &mut probes.probes {
        if probe.support_withheld {
            probe.supported_sigma = false;
            probe.supported = false;
            probe.pre_clip_reliable = false;
        }
        if probe.supported {
            supported += 1;
        }
    }
    probes.supported_fraction = supported as f64 / probes.probes.len().max(1) as f64;
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn joint_response_covariance(
    ids: &[looklab_model::realization::ResponseParamId],
    response: &[usize],
    bread: Vec<f64>,
    prior: &[f64],
    held: &[bool],
    gauge_rows: Vec<Vec<(usize, f64)>>,
    scores: &[Vec<f64>],
    sandwich_correction: bool,
    sampling: Option<&mut Vec<f64>>,
) -> looklab_model::file::ResponseCovarianceEstimate {
    use looklab_model::file::{
        MissingResponseCovariance, ResponseCovarianceAbsence, ResponseCovarianceEstimate,
    };
    let r = ids.len();
    let n = held.len();
    let absent = |reason| ResponseCovarianceEstimate {
        matrix: vec![0.0; r * r],
        band_factor: Default::default(),
        band_matrix: None,
        missing: ids
            .iter()
            .cloned()
            .map(|parameter| MissingResponseCovariance { parameter, reason })
            .collect(),
    };
    if scores.len() < 2 {
        return absent(ResponseCovarianceAbsence::InsufficientClusters);
    }
    let Ok(inverse) = projected_inverse(bread, held, gauge_rows) else {
        return absent(ResponseCovarianceAbsence::FactorizationFailed);
    };
    let (factor, band_factor) = response_cluster_factors(scores.len(), sandwich_correction);
    let mut covariance = vec![0.0; r * r];
    let mut projected = vec![0.0; r];
    for score in scores {
        for (i, &slot) in response.iter().enumerate() {
            projected[i] = crate::solve::dot(&inverse.values[slot * n..(slot + 1) * n], score);
        }
        for i in 0..r {
            for j in 0..=i {
                covariance[i * r + j] += factor * projected[i] * projected[j];
            }
        }
    }
    for i in 0..r {
        for j in 0..i {
            covariance[j * r + i] = covariance[i * r + j];
        }
    }
    if let Some(sampling) = sampling {
        sampling.clone_from(&covariance);
    }
    let mut band_matrix = covariance.clone();
    let band_extra = band_factor.get() * band_factor.get() - 1.0;
    for value in &mut band_matrix {
        *value *= band_extra;
    }
    let mut applied = vec![0.0; n];
    for (i, &slot) in response.iter().enumerate() {
        let z = &inverse.values[slot * n..(slot + 1) * n];
        for (row, value) in prior.chunks_exact(n).zip(&mut applied) {
            *value = crate::solve::dot(row, z);
        }
        for (j, &other) in response[..=i].iter().enumerate() {
            covariance[i * r + j] +=
                crate::solve::dot(&inverse.values[other * n..(other + 1) * n], &applied);
            covariance[j * r + i] = covariance[i * r + j];
        }
    }
    for (band, total) in band_matrix.iter_mut().zip(&covariance) {
        *band += total;
    }
    if covariance
        .iter()
        .chain(&band_matrix)
        .any(|value| !value.is_finite())
    {
        return absent(ResponseCovarianceAbsence::FactorizationFailed);
    }
    let missing = ids
        .iter()
        .zip(response)
        .filter(|&(_, &slot)| inverse.masked(core::iter::once((slot, [1.0, 0.0, 0.0])))[0])
        .map(|(parameter, _)| MissingResponseCovariance {
            parameter: parameter.clone(),
            reason: ResponseCovarianceAbsence::FactorizationFailed,
        })
        .collect();
    ResponseCovarianceEstimate {
        matrix: covariance,
        missing,
        band_factor,
        band_matrix: Some(band_matrix),
    }
}

pub(crate) fn clustered_scores(
    scores: impl IntoIterator<Item = (Option<crate::types::CaptureKey>, Vec<f64>)>,
) -> Vec<Vec<f64>> {
    let mut groups = std::collections::BTreeMap::new();
    let mut independent = Vec::new();
    for (capture, score) in scores {
        if let Some(capture) = capture {
            let group = groups
                .entry(capture)
                .or_insert_with(|| vec![0.0; score.len()]);
            for (sum, value) in group.iter_mut().zip(score) {
                *sum += value;
            }
        } else {
            independent.push(score);
        }
    }
    independent.extend(groups.into_values());
    independent
}

pub(crate) fn response_covariance(
    problem: &Problem,
    params: &Params,
    block: &BlockAcc,
    mut prior: Vec<f64>,
    per_image_gradient: &[Vec<f64>],
    options: &FitOptions,
) -> looklab_model::file::ResponseCovarianceEstimate {
    let layout = &problem.layout;
    let n = block.len();
    let priors = prior_diagonal(options, problem);
    let mut bread = block.spd_hessian.clone();
    for (local, global) in block.params.iter().enumerate() {
        prior[local * n + local] +=
            priors[*global] + crate::fit::look_identity_diagonal(layout, *global).0;
    }
    for (entry, penalty) in bread.iter_mut().zip(&prior) {
        *entry += penalty;
    }
    let held: Vec<_> = block
        .params
        .iter()
        .map(|&global| {
            layout.bound(global).is_some_and(|bound| {
                let value = params.theta[global];
                value <= bound.lower || value >= bound.upper
            })
        })
        .collect();
    let rows = scalar_gauge_rows(problem, block)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .filter_map(|(global, weight)| {
                    let local = block.local[global] as usize;
                    (local < n).then_some((local, weight))
                })
                .collect()
        })
        .collect();
    let scores = clustered_scores(
        problem
            .images
            .iter()
            .zip(per_image_gradient)
            .filter(|(image, _)| image.has_likelihood_mass())
            .map(|(image, score)| {
                (
                    image.capture_key,
                    block.params.iter().map(|&global| score[global]).collect(),
                )
            }),
    );
    let response: Vec<_> = layout
        .response
        .clone()
        .map(|global| block.local[global] as usize)
        .collect();
    joint_response_covariance(
        &problem.parameter_ids,
        &response,
        bread,
        &prior,
        &held,
        rows,
        &scores,
        options.sandwich_correction,
        None,
    )
}

use looklab_model::file::RESPONSE_PRIOR_PRECISION;

#[cfg(test)]
mod review_tests {
    #[test]
    fn joint_response_covariance_matches_replicated_capture_spread() {
        use looklab_model::realization::{ControlValue, ResponseComponent, ResponseParamId};
        let ids = ["highlight_tone", "shadow_tone"].map(|key| ResponseParamId {
            control: looklab_schema::ControlKey::new(key).unwrap(),
            value: ControlValue::Step(1),
            component: ResponseComponent::Tone,
            feature: 1,
        });
        // Two correlated settings and a fitted nuisance.
        let rows: Vec<[f64; 3]> = (0..32)
            .map(|i| match i {
                0..12 => [1.0, 0.0, 0.0],
                12..24 => [1.0, 1.0, 1.0],
                24..28 => [1.0, 1.0, 0.0],
                _ => [1.0, 0.0, 1.0],
            })
            .collect();
        let prior = vec![0.01, 0.0, 0.0, 0.0, 0.01, 0.0, 0.0, 0.0, 0.01];
        let mut bread = prior.clone();
        for row in &rows {
            for i in 0..3 {
                for j in 0..3 {
                    bread[i * 3 + j] += row[i] * row[j];
                }
            }
        }
        let inverse = projected_inverse(bread.clone(), &[false; 3], Vec::new()).unwrap();
        let repeats = 512;
        for clusters in [3, 7, 32] {
            for correlated in [false, true] {
                let mut mean = [0.0; 2];
                let mut empirical = [0.0; 4];
                let mut predicted = [0.0; 4];
                for seed in 0..repeats {
                    let sign = |index: usize| {
                        if (seed & index).count_ones().is_multiple_of(2) {
                            -1.0
                        } else {
                            1.0
                        }
                    };
                    let observations: Vec<_> = rows
                        .iter()
                        .enumerate()
                        .map(|(i, row)| {
                            sign(i + 1)
                                + if correlated {
                                    row[1] * sign(128 + i % clusters)
                                } else {
                                    0.0
                                }
                        })
                        .collect();
                    let rhs: [f64; 3] = core::array::from_fn(|i| {
                        rows.iter().zip(&observations).map(|(x, y)| x[i] * y).sum()
                    });
                    let fitted: [f64; 3] = core::array::from_fn(|i| {
                        crate::solve::dot(&inverse.values[i * 3..(i + 1) * 3], &rhs)
                    });
                    let mut scores = vec![vec![0.0; 3]; clusters];
                    for (i, (x, y)) in rows.iter().zip(&observations).enumerate() {
                        let residual = y - crate::solve::dot(x, &fitted);
                        for (slot, value) in scores[i % clusters].iter_mut().zip(x) {
                            *slot += value * residual;
                        }
                    }
                    let estimate = joint_response_covariance(
                        &ids,
                        &[1, 2],
                        bread.clone(),
                        &prior,
                        &[false; 3],
                        Vec::new(),
                        &scores,
                        true,
                        None,
                    );
                    assert!(estimate.missing.is_empty());
                    for i in 0..2 {
                        mean[i] += fitted[i + 1];
                        for j in 0..2 {
                            empirical[i * 2 + j] += fitted[i + 1] * fitted[j + 1];
                            predicted[i * 2 + j] += estimate.matrix[i * 2 + j];
                        }
                    }
                }
                for i in 0..2 {
                    for j in i..2 {
                        let observed = empirical[i * 2 + j] / repeats as f64
                            - mean[i] * mean[j] / (repeats * repeats) as f64;
                        let stated = predicted[i * 2 + j] / repeats as f64;
                        eprintln!(
                            "{clusters} clusters correlated={correlated} covariance ({i},{j}) stated/empirical {:.6}",
                            stated / observed
                        );
                        let bounds = if i == j { 0.85..=1.15 } else { 0.8..=1.2 };
                        assert!(bounds.contains(&(stated / observed)));
                    }
                }
            }
        }
    }

    use super::*;

    #[test]
    fn residual_prior_matches_sparse_grid_solve() {
        let lambda = 20.0;
        let prior = ResidualPrior::new(lambda);
        let n = RESIDUAL_GRID;
        let dim = n.pow(3);
        let identity = crate::fit::identity_weight(crate::layout::BlockKind::Residual);
        let diagonal: Vec<_> = crate::fit::residual_penalty_diagonal()
            .into_iter()
            .step_by(3)
            .map(|degree| identity + 2.0 * lambda * degree)
            .collect();
        let apply = |input: &[f64], output: &mut [f64]| {
            for index in 0..dim {
                let mut value = diagonal[index] * input[index];
                for stride in [1, n, n * n] {
                    let coordinate = index / stride % n;
                    if coordinate > 0 {
                        value -= 2.0 * lambda * input[index - stride];
                    }
                    if coordinate + 1 < n {
                        value -= 2.0 * lambda * input[index + stride];
                    }
                }
                output[index] = value;
            }
        };
        let probes = looklab_model::probes::v1();
        for index in [0, probes.probes.len() / 2, probes.probes.len() - 1] {
            let input = LookInput::new(probes.probes[index].xyz);
            let mut weights = vec![0.0; dim];
            for (&node, &weight) in input.residual.indices.iter().zip(&input.residual.weights) {
                weights[node] += weight;
            }
            let mut solution = vec![0.0; dim];
            crate::solve::conjugate_gradient(
                dim,
                apply,
                &diagonal,
                &weights,
                &mut solution,
                200,
                1e-12,
            );
            let expected = crate::solve::dot(&weights, &solution);
            let actual = prior.variance(&input);
            assert!(
                (actual - expected).abs() <= 1e-10 * expected,
                "{actual} != {expected}"
            );
        }
    }

    #[test]
    fn unpenalized_residual_prior_matches_independent_coefficients() {
        let prior = ResidualPrior::new(0.0);
        let identity = crate::fit::identity_weight(crate::layout::BlockKind::Residual);
        for probe in &looklab_model::probes::v1().probes {
            let input = LookInput::new(probe.xyz);
            let expected: f64 = input
                .residual
                .weights
                .iter()
                .map(|weight| weight * weight / identity)
                .sum();
            assert!((prior.variance(&input) - expected).abs() <= 1e-12);
        }
    }

    #[test]
    fn inverse_recovers_identity_across_batch_boundaries() {
        for n in [1, 2, 3, 4, 5, 6, 7, 8, 9, 17, 32, 33] {
            let mut matrix = vec![0.0; n * n];
            for i in 0..n {
                matrix[i * n + i] = 4.0;
                if i + 1 < n {
                    matrix[i * n + i + 1] = 0.5;
                    matrix[(i + 1) * n + i] = 0.5;
                }
            }
            let mut factored = matrix.clone();
            assert!(factor_in_place(&mut factored, n));
            let inverse = inverse_from_factor(&factored, n);
            for i in 0..n {
                for j in 0..n {
                    let product: f64 = (0..n).map(|k| matrix[i * n + k] * inverse[k * n + j]).sum();
                    let expected = if i == j { 1.0 } else { 0.0 };
                    assert!((product - expected).abs() < 1e-12, "n={n}, ({i}, {j})");
                }
            }
        }
    }

    #[test]
    fn objective_inverse_preserves_weak_curvature() {
        let inverse =
            projected_inverse(vec![1e8, 0.0, 0.0, 0.004], &[false; 2], Vec::new()).unwrap();
        assert_eq!(inverse[0], 1e-8);
        assert!((inverse[3] - 250.0).abs() < 1e-10);
    }

    #[test]
    fn objective_inverse_reports_indefinite_curvature() {
        assert!(matches!(
            projected_inverse(vec![1.0, 2.0, 2.0, 1.0], &[false; 2], Vec::new()),
            Err(FitError::UncertaintyFactorization)
        ));
    }

    #[test]
    fn undetermined_direction_is_distinct_from_a_projected_gauge() {
        let h = vec![1.0, 1.0, 1.0, 1.0];
        let entries = [(0, [1.0, 1.0, 0.0]), (1, [1.0, -1.0, 0.0])];
        let unknown = projected_inverse(h.clone(), &[false; 2], Vec::new()).unwrap();
        assert_eq!(unknown.masked(entries.into_iter()), [false, true, false]);
        let gauge = projected_inverse(h, &[false; 2], vec![vec![(0, 1.0), (1, -1.0)]]).unwrap();
        assert_eq!(gauge.masked(entries.into_iter()), [false; 3]);
        for (actual, expected) in unknown.iter().zip(gauge.iter()) {
            assert!((actual - expected).abs() < 1e-10);
        }
        assert!((unknown[0] - 0.25).abs() < 1e-10);
    }

    #[test]
    fn clusters_count_images_not_samples() {
        let probe = looklab_model::probes::v1().probes[0].xyz;
        let input = LookInput::new(probe);
        let samples: Vec<ClusterSample> = (0..3)
            .map(|_| ClusterSample {
                image: 0,
                s: input.s,
                h: input.h_in,
                c: input.c_in,
                weight: 1.0,
            })
            .collect();
        assert_eq!(probe_cluster_count(&samples, probe, 1, 0), 1);
        let mut two = samples.clone();
        two.push(ClusterSample {
            image: 1,
            ..samples[0]
        });
        assert_eq!(probe_cluster_count(&samples, probe, 2, 0), 1);
        assert_eq!(probe_cluster_count(&two, probe, 2, 0), 2);
    }

    #[test]
    fn support_hysteresis_holds_a_probe_through_the_exit_threshold() {
        let options = FitOptions::default();
        let fresh = mark_support(1.6, 0.0, 10.0, 5, 0.0, false, false, &options);
        assert!(!fresh.sigma);
        assert!(fresh.density);
        let held = mark_support(1.6, 0.0, 10.0, 5, 0.0, true, false, &options);
        assert!(held.sigma);
    }

    #[test]
    fn bias_hysteresis_holds_a_supported_probe_past_the_enter_threshold() {
        let options = FitOptions::default();
        let fresh = mark_support(0.2, 0.52, 10.0, 5, 0.0, false, false, &options);
        assert!(!fresh.bias);
        assert!(fresh.sigma);
        let held = mark_support(0.2, 0.52, 10.0, 5, 0.0, false, true, &options);
        assert!(held.bias);
    }

    #[test]
    fn small_cluster_factor_uses_one_sided_95_percent() {
        assert_eq!(small_cluster_factor(1), 0.0);
        assert_eq!(small_cluster_factor(2), 2.0);
        assert_eq!(small_cluster_factor(3), 1.5);
        let ratio = 6.313_751_514_7 / 1.644_853_626_951_472_2;
        assert!((small_cluster_band_factor(2).get() - ratio).abs() < 1e-9);
        for clusters in 2..100 {
            assert!(small_cluster_factor(clusters) > small_cluster_factor(clusters + 1));
            assert!(
                small_cluster_band_factor(clusters).get()
                    > small_cluster_band_factor(clusters + 1).get()
            );
        }
        assert!((student_t_95(6.0) - 1.943_180_280_5).abs() < 0.002);
        assert!(student_t_95(5.0) - student_t_95(6.0) < 0.075);
        assert!((small_cluster_factor(1_000_000) - 1.0).abs() < 1e-5);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn sandwich_meat_and_interval_are_separate() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 3,
            samples_per_image: 64,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions::default();
        let problem =
            crate::problem::Problem::new_with(&data.images, None, &options).expect("problem");
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let params = crate::fit::params_from_look(&problem, &look);
        let publish = |options| {
            crate::fit::look_only_probes(
                &problem,
                &params,
                &crate::types::StageLambdas::default(),
                None,
                options,
                None,
                None,
            )
            .expect("probe uncertainty")
            .0
        };
        let corrected = publish(&options);
        let raw_options = FitOptions {
            sandwich_correction: false,
            ..options
        };
        let raw = publish(&raw_options);
        let meat_only = publish(&FitOptions {
            prior_floor: false,
            ..raw_options
        });
        let band = 2.919_985_580_4 / 1.644_853_626_951_472_2;
        let mut observed_nonzero = false;
        for ((probe, raw), meat_only) in corrected
            .probes
            .iter()
            .zip(&raw.probes)
            .zip(&meat_only.probes)
        {
            if probe.support_withheld {
                continue;
            }
            for a in 0..3 {
                for b in 0..3 {
                    let meat = meat_only.post_covariance[a][b];
                    let expected = raw.post_covariance[a][b] + 0.5 * meat;
                    observed_nonzero |= meat.abs() > 1e-10;
                    assert!(
                        (probe.post_covariance[a][b] - expected).abs()
                            <= 1e-8 * expected.abs().max(1.0)
                    );
                }
            }
            let trace: f64 = (0..3)
                .map(|a| {
                    raw.post_covariance[a][a]
                        + (1.5 * band * band - 1.0) * meat_only.post_covariance[a][a]
                })
                .sum();
            assert!((probe.post_band_sigma() - trace.sqrt()).abs() <= 1e-8 * trace.sqrt().max(1.0));
        }
        assert!(observed_nonzero);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn single_cluster_has_no_sampling_covariance_or_support() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 1,
            samples_per_image: 64,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions::default();
        let problem =
            crate::problem::Problem::new_with(&data.images, None, &options).expect("problem");
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let params = crate::fit::params_from_look(&problem, &look);
        let (probes, _, _) = crate::fit::look_only_probes(
            &problem,
            &params,
            &crate::types::StageLambdas::default(),
            None,
            &options,
            None,
            None,
        )
        .expect("probe uncertainty");
        for probe in probes.probes {
            assert_eq!(
                probe.fit_covariance,
                looklab_model::file::FitCovarianceState::SingleCluster
            );
            assert_eq!(probe.sampling_covariance, Default::default());
            assert!(!probe.supported);
        }
    }

    #[cfg(feature = "synth")]
    #[test]
    fn singular_chroma_probes_are_finite_and_unsupported() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 64,
            ..crate::synth::SynthConfig::default()
        });
        let options = crate::types::FitOptions::default();
        let problem =
            crate::problem::Problem::new_with(&data.images, None, &options).expect("problem");
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let params = crate::fit::params_from_look(&problem, &look);
        let (probes, density, _) = crate::fit::look_only_probes(
            &problem,
            &params,
            &crate::types::StageLambdas::default(),
            None,
            &options,
            None,
            None,
        )
        .expect("probe uncertainty");
        let set = looklab_model::probes::v1();
        let mut neutral = 0usize;
        let mut chart = 0usize;
        for (index, probe) in probes.probes.iter().enumerate() {
            assert!(
                probe
                    .covariance
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite())
            );
            assert!(
                probe
                    .post_covariance
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite())
            );
            assert!(probe.sigma_de.is_finite());
            assert!(probe.post_sigma_de.is_finite());
            assert!(probe.bias_de.is_finite());
            if probe.post_covariance_state
                == looklab_model::file::PostCovarianceState::PartlyClipped
            {
                assert_eq!(probe.post_covariance, UNKNOWN_POST_COVARIANCE);
                assert!(!probe.supported);
                assert!(!probe.supported_sigma);
                assert!(!probe.pre_clip_reliable);
            } else if probe.support_withheld {
                neutral += 1;
                assert!(!probe.supported);
                assert!(!probe.supported_sigma);
                assert!(!probe.pre_clip_reliable);
                assert!(probe.covariance[0][0] > 0.0);
                assert_eq!(probe.covariance[1][1], UNKNOWN_VARIANCE);
                assert_eq!(probe.covariance[2][2], UNKNOWN_VARIANCE);
                assert_eq!(probe.post_covariance[1][1], UNKNOWN_VARIANCE);
                assert_eq!(probe.post_covariance[2][2], UNKNOWN_VARIANCE);
                assert!(probe.post_covariance[0][0] < UNKNOWN_VARIANCE);
            } else {
                chart += 1;
                let expected = mark_support(
                    probe.post_band_sigma(),
                    probe.bias_de,
                    probe.density,
                    probe.clusters,
                    density.floor,
                    false,
                    false,
                    &options,
                );
                assert_eq!(probe.supported_sigma, expected.sigma);
                assert_eq!(probe.supported, expected.all());
            }
            let input = LookInput::new(set.probes[index].xyz);
            let values = look.layer_values(&input);
            let paths = look.chroma_paths(&input, &values);
            if paths.singular() && paths.blend < 1.0 {
                assert!(probe.support_withheld);
            }
        }
        assert!(neutral > 0, "colorimetric look has no singular gray probe");
        assert!(chart > 0, "colorimetric look has no non-singular probe");
    }
}
