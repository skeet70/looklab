// SPDX-License-Identifier: AGPL-3.0-or-later
//! The optional layered explanation of a Look target (docs/02 §3.8): a noise-free
//! least-squares projection onto the layered Look under a weak identity prior.
//! It is derived from a published target and never part of an import.

#![allow(clippy::needless_range_loop)]

use looklab_color::Xyz;
use looklab_color::ucs::Ucs;
use looklab_model::basis::S_COEFS;
use looklab_model::{Look, LookDocument, LookInput, ProbeGroup, Target, probes};

use crate::downstream::checked_appearance;
use crate::lut_look::{
    DeltaSummary, LutLookError, Result, away_from_shoulders, delta_e, sample_points, summarize,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExplanationOptions {
    pub seed: u64,
    /// Scale on the photo fit's identity prior precision (docs/02 §4.1).
    pub identity_scale: f64,
    /// Gauss-Newton steps.
    pub max_iterations: usize,
}

impl Default for ExplanationOptions {
    fn default() -> Self {
        Self {
            seed: 0x6c75_742d_6c6f_6f6b,
            identity_scale: 0.1,
            max_iterations: 60,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayeredExplanation {
    pub look: Look,
    /// Post-clip ΔE between the explanation and the target over the document's
    /// supported probes.
    pub approximation: DeltaSummary,
    pub by_group: Vec<(ProbeGroup, DeltaSummary)>,
    pub iterations: usize,
}

/// Projects `document`'s target onto the layered Look. Samples whose target output
/// lies on the clip shoulders carry no weight; the identity prior holds what the
/// target leaves undetermined.
pub fn explain_lut_look(
    document: &LookDocument,
    options: ExplanationOptions,
) -> Result<LayeredExplanation> {
    let target = document.target()?;
    let mut prior = Look::colorimetric_spline()?;
    prior.clip = document.file.output_clip;
    let samples: Vec<(Xyz, Ucs)> = sample_points(options.seed)
        .into_iter()
        .filter_map(|xyz| {
            let encoded = target.encoded(xyz).ok()?;
            let appearance = target.appearance(xyz).ok()?;
            (away_from_shoulders(encoded) && checked_appearance(&prior, xyz).is_ok())
                .then_some((xyz, appearance))
        })
        .collect();
    if samples.is_empty() {
        return Err(LutLookError::Unsupported(
            "a target with no informative samples",
        ));
    }
    let projection = Projection::new(&prior, &samples, options.identity_scale);
    let (look, iterations) = projection.solve(prior.clone(), options.max_iterations)?;
    let (approximation, by_group) = approximation_error(document, &target, &look);
    Ok(LayeredExplanation {
        look,
        approximation,
        by_group,
        iterations,
    })
}

/// Precision of the photo fit's identity prior, times `scale`.
fn identity_precision(look: &Look, scale: f64) -> Vec<f64> {
    let layout = look.layout();
    let mut precision = vec![0.0_f64; layout.total];
    for (range, sd) in [
        (layout.tone.clone(), 8.0),
        (layout.tint_a.clone(), 2.0),
        (layout.tint_b.clone(), 2.0),
        (layout.g.clone(), 0.3),
        (layout.r.clone(), 15.0),
        (layout.lambda.clone(), 8.0),
        (layout.residual.clone(), 0.5),
    ] {
        precision[range].fill(scale / (sd * sd));
    }
    precision
}

struct Projection<'a> {
    samples: &'a [(Xyz, Ucs)],
    mean: Vec<f64>,
    precision: Vec<f64>,
    /// Indices of the non-negative tone increments.
    tone_beta: core::ops::Range<usize>,
    /// Λ's `C = 0` plane, held at the prior.
    lambda_plane: core::ops::Range<usize>,
}

struct Linearization {
    rows: Vec<Vec<(usize, [f64; 3])>>,
    residuals: Vec<[f64; 3]>,
}

impl<'a> Projection<'a> {
    fn new(prior: &Look, samples: &'a [(Xyz, Ucs)], identity_scale: f64) -> Self {
        let layout = prior.layout();
        Self {
            samples,
            mean: prior.coef_vector(),
            precision: identity_precision(prior, identity_scale),
            tone_beta: layout.tone.start + 1..layout.tone.end,
            lambda_plane: layout.lambda.start..layout.lambda.start + S_COEFS,
        }
    }

    fn solve(&self, mut look: Look, max_iterations: usize) -> Result<(Look, usize)> {
        let mut theta = look.coef_vector();
        let mut cost = self
            .cost(&look, &theta)
            .ok_or(LutLookError::Unsupported("an unrenderable identity prior"))?;
        let mut damping = 1.0e-3;
        let mut iterations = 0;
        while iterations < max_iterations {
            iterations += 1;
            let linearization = self.linearize(&look);
            let gradient = self.gradient(&linearization, &theta);
            let diagonal = self.normal_diagonal(&linearization);
            let mut accepted = false;
            for _ in 0..12 {
                let step = self.solve_normal(&linearization, &diagonal, damping, &gradient);
                let mut candidate_theta: Vec<f64> =
                    theta.iter().zip(&step).map(|(a, b)| a + b).collect();
                for index in self.tone_beta.clone() {
                    candidate_theta[index] = candidate_theta[index].max(0.0);
                }
                for index in self.lambda_plane.clone() {
                    candidate_theta[index] = theta[index];
                }
                let mut candidate = look.clone();
                let candidate_cost = candidate
                    .apply_coef(&candidate_theta)
                    .ok()
                    .and_then(|()| self.cost(&candidate, &candidate_theta));
                match candidate_cost {
                    Some(value) if value < cost => {
                        let decrease = cost - value;
                        look = candidate;
                        theta = candidate_theta;
                        cost = value;
                        damping = (damping / 3.0).max(1.0e-12);
                        accepted = decrease > 1.0e-10 * cost.max(1.0e-30);
                        break;
                    }
                    _ => damping *= 10.0,
                }
            }
            if !accepted {
                break;
            }
        }
        Ok((look, iterations))
    }

    /// `Σ |t − L(x)|² + Σ P_j (θ_j − m_j)²`, or `None` where a sample is unrenderable.
    fn cost(&self, look: &Look, theta: &[f64]) -> Option<f64> {
        let mut total = 0.0;
        for (xyz, target) in self.samples {
            checked_appearance(look, *xyz).ok()?;
            let predicted = look.eval(*xyz);
            let residual = [
                target.j - predicted.j,
                target.a - predicted.a,
                target.b - predicted.b,
            ];
            total += residual.iter().map(|value| value * value).sum::<f64>();
        }
        for index in 0..theta.len() {
            let delta = theta[index] - self.mean[index];
            total += self.precision[index] * delta * delta;
        }
        total.is_finite().then_some(total)
    }

    fn linearize(&self, look: &Look) -> Linearization {
        let mut rows = Vec::with_capacity(self.samples.len());
        let mut residuals = Vec::with_capacity(self.samples.len());
        for (xyz, target) in self.samples {
            let predicted = look.eval(*xyz);
            residuals.push([
                target.j - predicted.j,
                target.a - predicted.a,
                target.b - predicted.b,
            ]);
            rows.push(
                look.coef_jacobian(&LookInput::new(*xyz))
                    .into_iter()
                    .map(|term| (term.index, term.derivative))
                    .collect(),
            );
        }
        Linearization { rows, residuals }
    }

    /// `Jᵀ r − P (θ − m)`.
    fn gradient(&self, linearization: &Linearization, theta: &[f64]) -> Vec<f64> {
        let mut gradient: Vec<f64> = (0..theta.len())
            .map(|index| -self.precision[index] * (theta[index] - self.mean[index]))
            .collect();
        for (row, residual) in linearization.rows.iter().zip(&linearization.residuals) {
            for (index, derivative) in row {
                for channel in 0..3 {
                    gradient[*index] += derivative[channel] * residual[channel];
                }
            }
        }
        gradient
    }

    /// Diagonal of `JᵀJ + P`.
    fn normal_diagonal(&self, linearization: &Linearization) -> Vec<f64> {
        let mut diagonal = self.precision.clone();
        for row in &linearization.rows {
            for (index, derivative) in row {
                diagonal[*index] += derivative.iter().map(|value| value * value).sum::<f64>();
            }
        }
        diagonal
    }

    /// `(JᵀJ + P + μ diag(JᵀJ + P)) x`.
    fn apply_normal(
        &self,
        linearization: &Linearization,
        diagonal: &[f64],
        damping: f64,
        x: &[f64],
    ) -> Vec<f64> {
        let mut out: Vec<f64> = (0..x.len())
            .map(|index| (self.precision[index] + damping * diagonal[index]) * x[index])
            .collect();
        for row in &linearization.rows {
            let mut projected = [0.0_f64; 3];
            for (index, derivative) in row {
                for channel in 0..3 {
                    projected[channel] += derivative[channel] * x[*index];
                }
            }
            for (index, derivative) in row {
                for channel in 0..3 {
                    out[*index] += derivative[channel] * projected[channel];
                }
            }
        }
        out
    }

    /// Jacobi-preconditioned conjugate gradients on the damped normal equations.
    fn solve_normal(
        &self,
        linearization: &Linearization,
        diagonal: &[f64],
        damping: f64,
        rhs: &[f64],
    ) -> Vec<f64> {
        const MAX_STEPS: usize = 500;
        const TOLERANCE: f64 = 1.0e-10;
        let inverse: Vec<f64> = diagonal
            .iter()
            .map(|value| 1.0 / ((1.0 + damping) * value))
            .collect();
        let mut x = vec![0.0_f64; rhs.len()];
        let mut residual = rhs.to_vec();
        let mut preconditioned: Vec<f64> =
            residual.iter().zip(&inverse).map(|(r, m)| r * m).collect();
        let mut direction = preconditioned.clone();
        let mut rho = dot(&residual, &preconditioned);
        let threshold = TOLERANCE * TOLERANCE * dot(rhs, rhs);
        for _ in 0..MAX_STEPS {
            if dot(&residual, &residual) <= threshold {
                break;
            }
            let applied = self.apply_normal(linearization, diagonal, damping, &direction);
            let curvature = dot(&direction, &applied);
            if curvature.is_nan() || curvature <= 0.0 {
                break;
            }
            let alpha = rho / curvature;
            for index in 0..x.len() {
                x[index] += alpha * direction[index];
                residual[index] -= alpha * applied[index];
            }
            for index in 0..x.len() {
                preconditioned[index] = residual[index] * inverse[index];
            }
            let next = dot(&residual, &preconditioned);
            let beta = next / rho;
            rho = next;
            for index in 0..x.len() {
                direction[index] = preconditioned[index] + beta * direction[index];
            }
        }
        x
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn approximation_error(
    document: &LookDocument,
    target: &Target<'_>,
    look: &Look,
) -> (DeltaSummary, Vec<(ProbeGroup, DeltaSummary)>) {
    let support = document
        .uncertainty
        .support
        .as_ref()
        .map(|mask| mask.values.as_slice());
    let explanation = Target::Layered(look);
    let mut errors = Vec::new();
    let mut groups: std::collections::BTreeMap<ProbeGroup, Vec<f64>> =
        std::collections::BTreeMap::new();
    for (index, probe) in probes::v1().probes.into_iter().enumerate() {
        if support.is_some_and(|mask| mask.get(index).is_none_or(|value| *value <= 0.5)) {
            continue;
        }
        let (Ok(expected), Ok(explained)) = (
            target.appearance(probe.xyz),
            explanation.appearance(probe.xyz),
        ) else {
            continue;
        };
        let delta = delta_e(expected, explained);
        if delta.is_finite() {
            errors.push(delta);
            groups.entry(probe.group).or_default().push(delta);
        }
    }
    let by_group = groups
        .into_iter()
        .map(|(group, values)| (group, summarize(values)))
        .collect();
    (summarize(errors), by_group)
}
