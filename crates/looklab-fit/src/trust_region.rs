// SPDX-License-Identifier: AGPL-3.0-or-later
//! Preconditioned Steihaug truncated conjugate gradients for the final refinement.
//!
//! Minimizes `q(d) = g^T d + 0.5 d^T H d` subject to `||d||_M <= radius`, where `H` is an
//! indefinite symmetric operator supplied only through analytic Hessian-vector products. The
//! callback owns the full Hessian, including every penalty; this module adds no
//! regularization. The conjugate-gradient preconditioner is a caller-supplied SPD operator
//! `M^-1`, so an existing positive-GN factorization can be reused without eliminating the
//! indefinite `H`. The trust norm is `M` itself (Steihaug–Toint), whose norms of the iterates
//! follow from the conjugate-gradient recurrences without applying `M`. `Stationary` is
//! decided by the `M^-1`-norm relative residual `||g + H d|| / ||g||` of the returned step,
//! recomputed from a fresh Hessian-vector product.

use crate::layout::Bound;
use core::fmt;

/// `M`-inner products of the step `s` and the direction `p` (Conn, Gould & Toint,
/// *Trust-Region Methods*, 2000, §7.5.1).
#[derive(Clone, Copy, Debug, Default)]
struct PreconditionedNorms {
    /// `s^T M s`.
    step: f64,
    /// `s^T M p`.
    cross: f64,
    /// `p^T M p`.
    direction: f64,
}

impl PreconditionedNorms {
    fn step_norm(self) -> f64 {
        libm::sqrt(self.step.max(0.0))
    }

    /// `||s + tau p||_M`.
    fn combination(self, tau: f64) -> f64 {
        if !tau.is_finite() {
            return f64::INFINITY;
        }
        libm::sqrt((self.step + tau * (2.0 * self.cross + tau * self.direction)).max(0.0))
    }

    /// After `s += tau p`.
    fn advance(&mut self, tau: f64) {
        self.step += tau * (2.0 * self.cross + tau * self.direction);
        self.cross += tau * self.direction;
    }

    fn roots(self, radius: f64) -> Option<BoundaryRoots> {
        let step_norm = self.step_norm();
        let direction_norm = libm::sqrt(self.direction.max(0.0));
        let cosine = if step_norm == 0.0 || direction_norm == 0.0 {
            0.0
        } else {
            (self.cross / step_norm / direction_norm).clamp(-1.0, 1.0)
        };
        roots_from_norms(step_norm, direction_norm, cosine, radius)
    }
}

/// A positive finite trust-region radius.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, serde::Serialize)]
pub struct TrustRadius(f64);

impl TrustRadius {
    /// Returns `None` unless `value` is finite and strictly positive.
    pub fn checked(value: f64) -> Option<Self> {
        (value.is_finite() && value > 0.0).then_some(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }

    /// Multiplies by a finite factor in `(0, 1)`; `None` if the result is not positive finite.
    pub fn shrink(self, factor: f64) -> Option<Self> {
        if !(factor.is_finite() && factor > 0.0 && factor < 1.0) {
            return None;
        }
        Self::checked(self.0 * factor)
    }

    /// Multiplies by a finite factor greater than one; `None` if the result is not positive finite.
    pub fn expand(self, factor: f64) -> Option<Self> {
        if !(factor.is_finite() && factor > 1.0) {
            return None;
        }
        Self::checked(self.0 * factor)
    }
}

impl<'de> serde::Deserialize<'de> for TrustRadius {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <f64 as serde::Deserialize>::deserialize(deserializer)?;
        Self::checked(value)
            .ok_or_else(|| serde::de::Error::custom("expected a positive finite trust radius"))
    }
}

/// Why the truncated solve stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustRegionTermination {
    /// The fresh relative residual of `g + H d` met `relative_tolerance`.
    ///
    /// This is stationary in the explored Krylov subspace; it does not certify a minimum of
    /// an indefinite model.
    Stationary,
    /// The model minimizer along the final direction lay outside the region; the step is on
    /// the boundary.
    Boundary,
    /// The final direction had nonpositive curvature; the boundary step is the model's best
    /// point along it.
    NegativeCurvature,
    /// The gradient is zero. No curvature was probed, so a minimum is not certified.
    ZeroGradient,
}

/// Result of a completed truncated solve. `step` borrows the caller's scratch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrustRegionSolution<'a> {
    pub step: &'a [f64],
    /// `q(0) - q(step)` for the returned step.
    pub predicted_decrease: f64,
    /// The trust norm of the step.
    pub metric_norm: f64,
    /// Number of Hessian-vector products applied.
    pub iterations: usize,
    /// `M^-1` norm of `g + H step`.
    pub residual_norm: f64,
    /// `residual_norm` over the same norm of `g`; zero for a zero gradient.
    pub relative_residual: f64,
    pub termination: TrustRegionTermination,
}

/// Typed solver failure.
#[derive(Debug)]
pub enum TrustRegionError<E, P> {
    /// `gradient.len()` differs from the length of the held metric or the coordinates.
    DimensionMismatch { gradient: usize, metric: usize },
    /// The held metric has a non-positive or non-finite entry at `index`.
    InvalidMetric { index: usize },
    /// The relative residual tolerance must be finite and in `[0, 1)`.
    InvalidTolerance { tolerance: f64 },
    /// The preconditioner produced `r^T M^-1 r <= 0`.
    InvalidPreconditioner,
    /// The work limit of Hessian-vector products was exhausted.
    WorkLimit { iterations: usize },
    /// The solver arithmetic, a Hessian-vector product or a preconditioner output produced a
    /// non-finite value.
    Nonfinite,
    /// A search direction lost its descent property or its metric norm vanished.
    Breakdown,
    /// The analytic Hessian-vector product failed.
    Hessian(E),
    /// The analytic preconditioner failed.
    Preconditioner(P),
}

impl<E: fmt::Display, P: fmt::Display> fmt::Display for TrustRegionError<E, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DimensionMismatch { gradient, metric } => write!(
                f,
                "gradient dimension {gradient} differs from metric dimension {metric}"
            ),
            Self::InvalidMetric { index } => {
                write!(f, "metric diagonal entry {index} is not positive finite")
            }
            Self::InvalidTolerance { tolerance } => write!(
                f,
                "relative residual tolerance {tolerance} is not in [0, 1)"
            ),
            Self::InvalidPreconditioner => {
                write!(
                    f,
                    "preconditioner did not produce a positive residual curvature"
                )
            }
            Self::WorkLimit { iterations } => write!(
                f,
                "work limit exhausted after {iterations} Hessian-vector products"
            ),
            Self::Nonfinite => write!(f, "non-finite arithmetic in the trust-region solve"),
            Self::Breakdown => {
                write!(f, "trust-region search direction lost its descent property")
            }
            Self::Hessian(error) => write!(f, "Hessian-vector product failed: {error}"),
            Self::Preconditioner(error) => write!(f, "preconditioner failed: {error}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display, P: fmt::Debug + fmt::Display> std::error::Error
    for TrustRegionError<E, P>
{
}

/// Caller-owned buffers reused across solves. No allocation occurs inside an iteration.
#[derive(Clone, Debug, Default)]
pub struct TrustRegionScratch {
    step: Vec<f64>,
    hessian_step: Vec<f64>,
    residual: Vec<f64>,
    preconditioned: Vec<f64>,
    direction: Vec<f64>,
    product: Vec<f64>,
}

impl TrustRegionScratch {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    fn prepare(&mut self, dim: usize) {
        prepare_buffer(&mut self.step, dim);
        prepare_buffer(&mut self.hessian_step, dim);
        prepare_buffer(&mut self.residual, dim);
        prepare_buffer(&mut self.preconditioned, dim);
        prepare_buffer(&mut self.direction, dim);
        prepare_buffer(&mut self.product, dim);
    }
}

#[derive(Clone, Copy, Debug)]
struct ResidualProgress {
    residual_norm: f64,
    relative_residual: f64,
}

fn prepare_buffer(buffer: &mut Vec<f64>, dim: usize) {
    buffer.clear();
    buffer.resize(dim, 0.0);
}

/// Solve the trust-region subproblem.
///
/// `hessian_product` applies the full symmetric `H`; `precondition` applies an SPD
/// preconditioner `M^-1` to a residual, and `M` is the trust norm. The caller owns
/// acceptance, ratio updates and radius policy. `relative_tolerance` bounds the `M^-1`-norm
/// relative residual reported with `Stationary`.
///
/// Returns `Err(WorkLimit)` rather than a partial step when the product budget is exhausted.
/// The final Hessian-vector product used for the returned diagnostics is charged to
/// `work_limit`.
/// `ZeroGradient` returns an unchanged zero step and is not a minimum certificate.
pub(crate) fn solve<'s, E, P>(
    gradient: &[f64],
    radius: TrustRadius,
    work_limit: usize,
    relative_tolerance: f64,
    mut hessian_product: impl FnMut(&[f64], &mut [f64]) -> Result<(), E>,
    mut precondition: impl FnMut(&[f64], &mut [f64]) -> Result<(), P>,
    scratch: &'s mut TrustRegionScratch,
) -> Result<TrustRegionSolution<'s>, TrustRegionError<E, P>> {
    let dim = gradient.len();
    if !(0.0..1.0).contains(&relative_tolerance) {
        return Err(TrustRegionError::InvalidTolerance {
            tolerance: relative_tolerance,
        });
    }

    scratch.prepare(dim);
    let TrustRegionScratch {
        step,
        hessian_step,
        residual,
        preconditioned,
        direction,
        product,
    } = scratch;

    if gradient.iter().all(|value| *value == 0.0) {
        return Ok(TrustRegionSolution {
            step: &step[..],
            predicted_decrease: 0.0,
            metric_norm: 0.0,
            iterations: 0,
            residual_norm: 0.0,
            relative_residual: 0.0,
            termination: TrustRegionTermination::ZeroGradient,
        });
    }
    if gradient.iter().any(|value| !value.is_finite()) {
        return Err(TrustRegionError::Nonfinite);
    }

    residual.copy_from_slice(gradient);
    let mut rho =
        precondition_residual::<E, P>(&residual[..], &mut precondition, &mut preconditioned[..])?;
    if rho <= 0.0 {
        return Err(TrustRegionError::InvalidPreconditioner);
    }
    let rho0 = rho;
    for (p, z) in direction.iter_mut().zip(preconditioned.iter()) {
        *p = -*z;
    }
    let mut norms = PreconditionedNorms {
        direction: rho,
        ..PreconditionedNorms::default()
    };
    let mut iterations = 0usize;

    loop {
        if iterations >= work_limit {
            return Err(TrustRegionError::WorkLimit { iterations });
        }

        hessian_product(&direction[..], &mut product[..]).map_err(TrustRegionError::Hessian)?;
        if product.iter().any(|value| !value.is_finite()) {
            return Err(TrustRegionError::Nonfinite);
        }
        iterations += 1;

        let curvature = dot(direction, product);
        if !curvature.is_finite() {
            return Err(TrustRegionError::Nonfinite);
        }
        let directional = dot(residual, direction);
        if !directional.is_finite() {
            return Err(TrustRegionError::Nonfinite);
        }
        // `q(d + tau p) - q(d) = tau (r.p) + 0.5 tau^2 (p.Hp)`.
        if directional > 0.0 || (directional == 0.0 && curvature >= 0.0) {
            return Err(TrustRegionError::Breakdown);
        }

        if curvature <= 0.0 {
            let Some(roots) = norms.roots(radius.get()) else {
                return Err(TrustRegionError::Nonfinite);
            };
            let (Some(positive_scale), Some(negative_scale)) = (roots.positive, roots.negative)
            else {
                return Err(TrustRegionError::Nonfinite);
            };
            let positive_q = endpoint_quadratic(
                gradient,
                step,
                hessian_step,
                direction,
                product,
                positive_scale,
                roots.direction_norm,
            );
            let negative_q = endpoint_quadratic(
                gradient,
                step,
                hessian_step,
                direction,
                product,
                negative_scale,
                roots.direction_norm,
            );
            let scale = match (positive_q, negative_q) {
                (Some(positive), Some(negative)) => {
                    if negative < positive {
                        negative_scale
                    } else {
                        positive_scale
                    }
                }
                _ => return Err(TrustRegionError::Nonfinite),
            };
            if !apply_boundary_step(
                step,
                hessian_step,
                residual,
                direction,
                product,
                scale,
                roots.direction_norm,
            ) {
                return Err(TrustRegionError::Nonfinite);
            }
            norms.advance(scale / roots.direction_norm);
            refresh_hessian::<E, P>(
                gradient,
                &mut hessian_product,
                &step[..],
                &mut hessian_step[..],
                &mut residual[..],
                &mut iterations,
                work_limit,
            )?;
            let fresh = fresh_progress::<E, P>(
                &residual[..],
                rho0,
                &mut precondition,
                &mut preconditioned[..],
            )?;
            return finish(
                &step[..],
                gradient,
                &hessian_step[..],
                // The step lies on the boundary; its recurrence norm can underflow.
                radius.get(),
                fresh,
                iterations,
                TrustRegionTermination::NegativeCurvature,
            )
            .ok_or(TrustRegionError::Nonfinite);
        }

        let alpha = -directional / curvature;
        if alpha.is_nan() || alpha < 0.0 {
            return Err(TrustRegionError::Nonfinite);
        }
        if alpha == 0.0 {
            return Err(TrustRegionError::Breakdown);
        }

        let boundary = if alpha.is_infinite() {
            true
        } else {
            let candidate = norms.combination(alpha);
            !candidate.is_finite() || candidate >= radius.get()
        };
        if boundary {
            let Some(roots) = norms.roots(radius.get()) else {
                return Err(TrustRegionError::Nonfinite);
            };
            let Some(scale) = roots.positive else {
                return Err(TrustRegionError::Nonfinite);
            };
            if !apply_boundary_step(
                step,
                hessian_step,
                residual,
                direction,
                product,
                scale,
                roots.direction_norm,
            ) {
                return Err(TrustRegionError::Nonfinite);
            }
            norms.advance(scale / roots.direction_norm);
            refresh_hessian::<E, P>(
                gradient,
                &mut hessian_product,
                &step[..],
                &mut hessian_step[..],
                &mut residual[..],
                &mut iterations,
                work_limit,
            )?;
            let fresh = fresh_progress::<E, P>(
                &residual[..],
                rho0,
                &mut precondition,
                &mut preconditioned[..],
            )?;
            return finish(
                &step[..],
                gradient,
                &hessian_step[..],
                radius.get(),
                fresh,
                iterations,
                TrustRegionTermination::Boundary,
            )
            .ok_or(TrustRegionError::Nonfinite);
        }

        if !apply_step(step, hessian_step, residual, direction, product, alpha) {
            return Err(TrustRegionError::Nonfinite);
        }
        norms.advance(alpha);
        let rho_next = precondition_residual::<E, P>(
            &residual[..],
            &mut precondition,
            &mut preconditioned[..],
        )?;
        if rho_next == 0.0 && residual.iter().any(|value| *value != 0.0) {
            return Err(TrustRegionError::InvalidPreconditioner);
        }
        if preconditioned_candidate(rho_next, rho0, relative_tolerance) {
            refresh_hessian::<E, P>(
                gradient,
                &mut hessian_product,
                &step[..],
                &mut hessian_step[..],
                &mut residual[..],
                &mut iterations,
                work_limit,
            )?;
            let rho_refreshed = precondition_residual::<E, P>(
                &residual[..],
                &mut precondition,
                &mut preconditioned[..],
            )?;
            if rho_refreshed == 0.0 && residual.iter().any(|value| *value != 0.0) {
                return Err(TrustRegionError::InvalidPreconditioner);
            }
            let fresh = preconditioned_progress(rho_refreshed, rho0);
            if fresh.is_some_and(|progress| progress.relative_residual <= relative_tolerance) {
                return finish(
                    &step[..],
                    gradient,
                    &hessian_step[..],
                    norms.step_norm(),
                    fresh,
                    iterations,
                    TrustRegionTermination::Stationary,
                )
                .ok_or(TrustRegionError::Nonfinite);
            }
            for (p, z) in direction.iter_mut().zip(preconditioned.iter()) {
                *p = -*z;
            }
            norms.cross = -dot(step, residual);
            norms.direction = rho_refreshed;
            rho = rho_refreshed;
            continue;
        }
        let beta = rho_next / rho;
        if !beta.is_finite() {
            return Err(TrustRegionError::Nonfinite);
        }
        // `p' = -z' + beta p`, with `<s', z'>_M = s'^T r'` and `<z', p>_M = r'^T p`.
        let residual_direction = dot(residual, direction);
        norms.cross = beta * norms.cross - dot(step, residual);
        norms.direction = rho_next + beta * (beta * norms.direction - 2.0 * residual_direction);
        for (p, z) in direction.iter_mut().zip(preconditioned.iter()) {
            *p = -*z + beta * *p;
        }
        if direction.iter().any(|value| !value.is_finite()) {
            return Err(TrustRegionError::Nonfinite);
        }
        rho = rho_next;
    }
}

/// Cauchy ray `-alpha v` for a descent direction `v`, bounded by the trust radius.
/// Nocedal & Wright, *Numerical Optimization*, 2nd ed., §4.1.
#[derive(Clone, Copy)]
pub(crate) struct CauchyRay {
    /// The trust norm of `v`.
    metric_gradient_norm: f64,
    maximum_length: f64,
}

impl CauchyRay {
    /// The ray along `v = M^-1 g` in the norm of `M`, given `v` and `H v`.
    pub(crate) fn preconditioned(
        gradient: &[f64],
        preconditioned: &[f64],
        hessian_preconditioned: &[f64],
    ) -> Option<Self> {
        if preconditioned.len() != gradient.len() || hessian_preconditioned.len() != gradient.len()
        {
            return None;
        }
        let slope = dot(gradient, preconditioned);
        let curvature = dot(preconditioned, hessian_preconditioned);
        if !(slope.is_finite() && slope > 0.0 && curvature.is_finite()) {
            return None;
        }
        let maximum_length = if curvature > 0.0 {
            slope / curvature
        } else {
            f64::INFINITY
        };
        Some(Self {
            metric_gradient_norm: libm::sqrt(slope),
            maximum_length,
        })
    }

    pub(crate) fn step_length(self, radius: TrustRadius) -> Option<f64> {
        let alpha = (radius.get() / self.metric_gradient_norm).min(self.maximum_length);
        (alpha.is_finite() && alpha > 0.0).then_some(alpha)
    }

    /// The trust norm of `alpha v`.
    pub(crate) fn metric_length(self, alpha: f64) -> f64 {
        alpha * self.metric_gradient_norm
    }
}

/// `q(0) - q(step)` for `q(d) = g^T d + 0.5 d^T H d`, given `hessian_step = H step`.
/// Returns `None` for mismatched lengths or a non-finite result.
pub fn predicted_decrease(gradient: &[f64], step: &[f64], hessian_step: &[f64]) -> Option<f64> {
    if gradient.len() != step.len() || hessian_step.len() != step.len() {
        return None;
    }
    let linear = dot(gradient, step);
    let quadratic = dot(step, hessian_step);
    let value = -(linear + 0.5 * quadratic);
    value.is_finite().then_some(value)
}

/// Current values and box bounds of the coordinates a bounded step moves.
#[derive(Clone, Copy)]
pub(crate) struct BoxedCoordinates<'a> {
    pub values: &'a [f64],
    pub bounds: &'a [Option<Bound>],
}

/// Buffers of [`solve_bounded`], reused across solves.
#[derive(Clone, Debug, Default)]
pub(crate) struct BoundedScratch {
    solver: TrustRegionScratch,
    held: Vec<bool>,
    step: Vec<f64>,
    gradient: Vec<f64>,
    product: Vec<f64>,
}

/// A feasible step of [`solve_bounded`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct BoundedSolution<'a> {
    pub step: &'a [f64],
    /// `sqrt(||d_H||^2 + ||d_F||^2)` over the held and free parts of the step.
    pub metric_norm: f64,
    /// Hessian-vector products over every subspace solve and gradient shift.
    pub iterations: usize,
    /// Relative residual of the last subspace solve, against its shifted gradient.
    pub relative_residual: f64,
    pub termination: TrustRegionTermination,
}

/// Trust-region step for `q(d) = gᵀd + ½dᵀHd` subject to `lower ≤ x + d ≤ upper`, by an
/// active-set iteration over [`solve`].
///
/// The held set starts with the coordinates on a bound that `g` pushes outward, at zero step.
/// Each pass solves on the free coordinates from the held step `d_H`: gradient `P(g + H d_H)`,
/// operator `PHP`, preconditioner `P M⁻¹ P` and radius `√(Δ² − ‖d_H‖²)`, with `P` zeroing
/// held coordinates. `‖d_H‖` is measured in the diagonal `held_metric` and the free step over
/// the masked preconditioner. A free coordinate the pass carries past its bound joins the held
/// set at that bound and the pass repeats. Each repeat holds at least one more coordinate, a
/// held coordinate moves no farther than the pass that held it proposed, and the returned step
/// is feasible with `√(‖d_H‖² + ‖d_F‖²) ≤ Δ`. A pass whose crossings would put `‖d_H‖` at or
/// past `Δ` instead returns that pass's step cut at the first bound it crosses.
/// `ZeroGradient` is returned only when the first pass has no free gradient. `work_limit`
/// bounds the products over all passes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn solve_bounded<'s, E, P>(
    gradient: &[f64],
    held_metric: &[f64],
    radius: TrustRadius,
    work_limit: usize,
    relative_tolerance: f64,
    coordinates: BoxedCoordinates<'_>,
    mut hessian_product: impl FnMut(&[f64], &mut [f64]) -> Result<(), E>,
    mut precondition: impl FnMut(&[f64], &mut [f64]) -> Result<(), P>,
    scratch: &'s mut BoundedScratch,
) -> Result<BoundedSolution<'s>, TrustRegionError<E, P>> {
    let dim = gradient.len();
    for length in [
        held_metric.len(),
        coordinates.values.len(),
        coordinates.bounds.len(),
    ] {
        if length != dim {
            return Err(TrustRegionError::DimensionMismatch {
                gradient: dim,
                metric: length,
            });
        }
    }
    if let Some(index) = held_metric
        .iter()
        .position(|value| !(value.is_finite() && *value > 0.0))
    {
        return Err(TrustRegionError::InvalidMetric { index });
    }
    let BoundedScratch {
        solver,
        held,
        step,
        gradient: shifted,
        product,
    } = scratch;
    held.clear();
    held.extend(
        coordinates
            .bounds
            .iter()
            .zip(coordinates.values)
            .zip(gradient)
            .map(|((bound, value), slope)| bound.is_some_and(|bound| bound.binds(*value, *slope))),
    );
    prepare_buffer(step, dim);
    prepare_buffer(shifted, dim);
    prepare_buffer(product, dim);
    let mut iterations = 0usize;
    let mut first = true;
    loop {
        if step.iter().any(|value| *value != 0.0) {
            if iterations >= work_limit {
                return Err(TrustRegionError::WorkLimit { iterations });
            }
            hessian_product(&step[..], &mut product[..]).map_err(TrustRegionError::Hessian)?;
            iterations += 1;
        } else {
            product.fill(0.0);
        }
        for index in 0..dim {
            shifted[index] = if held[index] {
                0.0
            } else {
                gradient[index] + product[index]
            };
        }
        if shifted.iter().any(|value| !value.is_finite()) {
            return Err(TrustRegionError::Nonfinite);
        }
        let spent = metric_norm(held_metric, step);
        let remaining = if spent == 0.0 {
            Some(radius)
        } else {
            TrustRadius::checked(libm::sqrt(
                ((radius.get() - spent) * (radius.get() + spent)).max(0.0),
            ))
        };
        let Some(remaining) = remaining else {
            return Ok(BoundedSolution {
                step: &step[..],
                metric_norm: spent,
                iterations,
                relative_residual: 0.0,
                termination: TrustRegionTermination::Boundary,
            });
        };
        let held_view = &held[..];
        let solution = solve(
            &shifted[..],
            remaining,
            work_limit.saturating_sub(iterations),
            relative_tolerance,
            |direction, out| {
                hessian_product(direction, out)?;
                mask(out, held_view);
                Ok(())
            },
            |residual, out| {
                precondition(residual, out)?;
                mask(out, held_view);
                Ok(())
            },
            solver,
        )
        .map_err(|failure| match failure {
            TrustRegionError::WorkLimit { iterations: inner } => TrustRegionError::WorkLimit {
                iterations: iterations + inner,
            },
            other => other,
        })?;
        iterations += solution.iterations;
        let relative_residual = solution.relative_residual;
        let termination = match solution.termination {
            TrustRegionTermination::ZeroGradient if first => {
                return Ok(BoundedSolution {
                    step: &step[..],
                    metric_norm: spent,
                    iterations,
                    relative_residual: 0.0,
                    termination: TrustRegionTermination::ZeroGradient,
                });
            }
            TrustRegionTermination::ZeroGradient => TrustRegionTermination::Stationary,
            other => other,
        };
        for (total, (free, held)) in step.iter_mut().zip(solution.step.iter().zip(&held[..])) {
            if !held {
                *total = *free;
            }
        }
        if let Some(fraction) =
            box_truncation(&step[..], &held[..], coordinates, held_metric, radius.get())
        {
            for index in 0..dim {
                if held[index] {
                    continue;
                }
                step[index] *= fraction;
                if let Some(bound) = coordinates.bounds[index] {
                    let value = coordinates.values[index];
                    step[index] = bound.project(value + step[index]) - value;
                }
            }
            return Ok(BoundedSolution {
                step: &step[..],
                metric_norm: libm::hypot(spent, fraction * solution.metric_norm),
                iterations,
                relative_residual,
                termination: TrustRegionTermination::Boundary,
            });
        }
        first = false;
        let mut crossed = false;
        for index in 0..dim {
            let Some(bound) = coordinates.bounds[index] else {
                continue;
            };
            if held[index] {
                continue;
            }
            let value = coordinates.values[index];
            let landed = value + step[index];
            if landed < bound.lower || landed > bound.upper {
                held[index] = true;
                step[index] = bound.project(landed) - value;
                crossed = true;
            }
        }
        if !crossed {
            return Ok(BoundedSolution {
                step: &step[..],
                metric_norm: libm::hypot(spent, solution.metric_norm),
                iterations,
                relative_residual,
                termination,
            });
        }
        for (value, held) in step.iter_mut().zip(&held[..]) {
            if !held {
                *value = 0.0;
            }
        }
    }
}

/// The largest `α ∈ (0, 1)` with `x + α d` inside the box, when holding the free coordinates
/// `d` carries past a bound would put the held step's norm at or past `radius`.
fn box_truncation(
    step: &[f64],
    held: &[bool],
    coordinates: BoxedCoordinates<'_>,
    metric: &[f64],
    radius: f64,
) -> Option<f64> {
    let mut fraction = 1.0_f64;
    let mut held_squared = 0.0_f64;
    for (index, value) in step.iter().enumerate() {
        let moved = if held[index] {
            *value
        } else {
            let Some(bound) = coordinates.bounds[index] else {
                continue;
            };
            let start = coordinates.values[index];
            let landed = start + value;
            if landed >= bound.lower && landed <= bound.upper {
                continue;
            }
            let projected = bound.project(landed) - start;
            fraction = fraction.min(projected / value);
            projected
        };
        held_squared += metric[index] * moved * moved;
    }
    (fraction > 0.0 && libm::sqrt(held_squared) >= radius).then_some(fraction)
}

fn mask(values: &mut [f64], held: &[bool]) {
    for (value, held) in values.iter_mut().zip(held) {
        if *held {
            *value = 0.0;
        }
    }
}

fn finish<'a>(
    step: &'a [f64],
    gradient: &[f64],
    hessian_step: &[f64],
    metric_norm: f64,
    fresh: Option<ResidualProgress>,
    iterations: usize,
    termination: TrustRegionTermination,
) -> Option<TrustRegionSolution<'a>> {
    let predicted_decrease = predicted_decrease(gradient, step, hessian_step)?;
    if !metric_norm.is_finite() {
        return None;
    }
    let ResidualProgress {
        residual_norm,
        relative_residual,
    } = fresh?;
    Some(TrustRegionSolution {
        step,
        predicted_decrease,
        metric_norm,
        iterations,
        residual_norm,
        relative_residual,
        termination,
    })
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn max_abs(values: &[f64]) -> f64 {
    values
        .iter()
        .fold(0.0_f64, |max, value| max.max(value.abs()))
}

/// `sqrt(r^T M^-1 r)` and its ratio to `sqrt(g^T M^-1 g)`, from `rho = r^T M^-1 r`.
fn preconditioned_progress(rho: f64, rho0: f64) -> Option<ResidualProgress> {
    let residual_norm = libm::sqrt(rho.max(0.0));
    let relative_residual = libm::sqrt(rho.max(0.0) / rho0);
    (residual_norm.is_finite() && relative_residual.is_finite()).then_some(ResidualProgress {
        residual_norm,
        relative_residual,
    })
}

fn fresh_progress<E, P>(
    residual: &[f64],
    rho0: f64,
    precondition: &mut impl FnMut(&[f64], &mut [f64]) -> Result<(), P>,
    preconditioned: &mut [f64],
) -> Result<Option<ResidualProgress>, TrustRegionError<E, P>> {
    let rho = precondition_residual::<E, P>(residual, precondition, preconditioned)?;
    Ok(preconditioned_progress(rho, rho0))
}

fn metric_norm(diagonal: &[f64], values: &[f64]) -> f64 {
    let scale = max_abs(values);
    if scale == 0.0 {
        return 0.0;
    }
    if !scale.is_finite() {
        return f64::INFINITY;
    }
    let mut max = 0.0_f64;
    for (weight, value) in diagonal.iter().zip(values) {
        let entry = libm::sqrt(*weight) * (value / scale);
        max = max.max(entry.abs());
    }
    if max == 0.0 {
        return 0.0;
    }
    let sum: f64 = diagonal
        .iter()
        .zip(values)
        .map(|(weight, value)| {
            let entry = libm::sqrt(*weight) * (value / scale) / max;
            entry * entry
        })
        .sum();
    scale * max * libm::sqrt(sum)
}

#[derive(Clone, Copy, Debug)]
struct BoundaryRoots {
    direction_norm: f64,
    positive: Option<f64>,
    negative: Option<f64>,
}

/// Both roots of `||d + tau p||^2 = radius^2` from `||d||`, `||p||` and
/// `c = <d,p> / (||d|| ||p||)`.
///
/// With `r = ||d|| / radius` and `w = tau ||p|| / radius`, the roots are
/// `w = -c r +/- sqrt(1 - r^2 (1 - c^2))`.
fn roots_from_norms(
    step_norm: f64,
    direction_norm: f64,
    cosine: f64,
    radius: f64,
) -> Option<BoundaryRoots> {
    if !(step_norm.is_finite() && direction_norm.is_finite()) || direction_norm == 0.0 {
        return None;
    }
    if step_norm > radius {
        return None;
    }
    let ratio = (step_norm / radius).min(1.0);
    if !cosine.is_finite() {
        return None;
    }
    let sine_squared = (1.0 - cosine * cosine).max(0.0);
    let discriminant = (1.0 - ratio * ratio * sine_squared).max(0.0);
    let root = libm::sqrt(discriminant);
    let cross = cosine * ratio;
    let positive = (root - cross).max(0.0);
    let negative = (-root - cross).min(0.0);
    Some(BoundaryRoots {
        direction_norm,
        positive: boundary_scale(positive, radius),
        negative: boundary_scale(negative, radius),
    })
}

fn boundary_scale(w: f64, radius: f64) -> Option<f64> {
    if !w.is_finite() {
        return None;
    }
    if w == 0.0 {
        return Some(0.0);
    }
    let scale = w * radius;
    (scale.is_finite() && scale != 0.0).then_some(scale)
}

fn endpoint_quadratic(
    gradient: &[f64],
    step: &[f64],
    hessian_step: &[f64],
    direction: &[f64],
    product: &[f64],
    scale: f64,
    direction_norm: f64,
) -> Option<f64> {
    if !(scale.is_finite() && direction_norm.is_finite() && direction_norm > 0.0) {
        return None;
    }
    let mut linear = 0.0_f64;
    let mut quadratic = 0.0_f64;
    for index in 0..step.len() {
        let delta = scale * (direction[index] / direction_norm);
        let hessian_delta = scale * (product[index] / direction_norm);
        let candidate = step[index] + delta;
        let hessian_candidate = hessian_step[index] + hessian_delta;
        if !(candidate.is_finite() && hessian_candidate.is_finite()) {
            return None;
        }
        linear += gradient[index] * candidate;
        quadratic += candidate * hessian_candidate;
    }
    let value = linear + 0.5 * quadratic;
    value.is_finite().then_some(value)
}

fn apply_boundary_step(
    step: &mut [f64],
    hessian_step: &mut [f64],
    residual: &mut [f64],
    direction: &[f64],
    product: &[f64],
    scale: f64,
    direction_norm: f64,
) -> bool {
    if scale == 0.0 {
        return true;
    }
    if !(scale.is_finite() && direction_norm.is_finite() && direction_norm > 0.0) {
        return false;
    }
    let mut finite = true;
    for index in 0..step.len() {
        let delta = scale * (direction[index] / direction_norm);
        let hessian_delta = scale * (product[index] / direction_norm);
        step[index] += delta;
        hessian_step[index] += hessian_delta;
        residual[index] += hessian_delta;
        finite &= step[index].is_finite()
            && hessian_step[index].is_finite()
            && residual[index].is_finite();
    }
    finite
}

fn refresh_hessian<E, P>(
    gradient: &[f64],
    hessian_product: &mut impl FnMut(&[f64], &mut [f64]) -> Result<(), E>,
    step: &[f64],
    hessian_step: &mut [f64],
    residual: &mut [f64],
    iterations: &mut usize,
    work_limit: usize,
) -> Result<(), TrustRegionError<E, P>> {
    if *iterations >= work_limit {
        return Err(TrustRegionError::WorkLimit {
            iterations: *iterations,
        });
    }
    hessian_product(step, hessian_step).map_err(TrustRegionError::Hessian)?;
    *iterations += 1;
    if hessian_step.iter().any(|value| !value.is_finite()) {
        return Err(TrustRegionError::Nonfinite);
    }
    for ((entry, gradient), product) in residual
        .iter_mut()
        .zip(gradient.iter())
        .zip(hessian_step.iter())
    {
        *entry = *gradient + *product;
        if !entry.is_finite() {
            return Err(TrustRegionError::Nonfinite);
        }
    }
    Ok(())
}

fn precondition_residual<E, P>(
    residual: &[f64],
    precondition: &mut impl FnMut(&[f64], &mut [f64]) -> Result<(), P>,
    preconditioned: &mut [f64],
) -> Result<f64, TrustRegionError<E, P>> {
    precondition(residual, preconditioned).map_err(TrustRegionError::Preconditioner)?;
    if preconditioned.iter().any(|value| !value.is_finite()) {
        return Err(TrustRegionError::Nonfinite);
    }
    let rho = dot(residual, preconditioned);
    if !(rho.is_finite() && rho >= 0.0) {
        return Err(TrustRegionError::InvalidPreconditioner);
    }
    Ok(rho)
}

/// `rho <= 0 || sqrt(rho / initial) <= tolerance`.
fn preconditioned_candidate(rho: f64, initial: f64, tolerance: f64) -> bool {
    if rho <= 0.0 {
        return true;
    }
    let ratio = rho / initial;
    if !ratio.is_finite() {
        return false;
    }
    libm::sqrt(ratio) <= tolerance
}

fn apply_step(
    step: &mut [f64],
    hessian_step: &mut [f64],
    residual: &mut [f64],
    direction: &[f64],
    product: &[f64],
    amount: f64,
) -> bool {
    let mut finite = true;
    for index in 0..step.len() {
        let delta = amount * direction[index];
        let hessian_delta = amount * product[index];
        step[index] += delta;
        hessian_step[index] += hessian_delta;
        residual[index] += hessian_delta;
        finite &= step[index].is_finite()
            && hessian_step[index].is_finite()
            && residual[index].is_finite();
    }
    finite
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CallbackError {
        Failed,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct OwnedSolution {
        step: Vec<f64>,
        predicted_decrease: f64,
        metric_norm: f64,
        iterations: usize,
        residual_norm: f64,
        relative_residual: f64,
        termination: TrustRegionTermination,
    }

    fn dense_apply(matrix: &[f64], dim: usize, vector: &[f64]) -> Vec<f64> {
        (0..dim)
            .map(|row| {
                (0..dim)
                    .map(|column| matrix[row * dim + column] * vector[column])
                    .sum()
            })
            .collect()
    }

    fn run(
        gradient: &[f64],
        metric: &[f64],
        matrix: &[f64],
        radius: f64,
        work_limit: usize,
        tolerance: f64,
    ) -> Result<OwnedSolution, TrustRegionError<CallbackError, CallbackError>> {
        let dim = gradient.len();
        let mut scratch = TrustRegionScratch::new();
        let radius = TrustRadius::checked(radius).expect("positive test radius");
        let result = solve(
            gradient,
            radius,
            work_limit,
            tolerance,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                for row in 0..dim {
                    out[row] = (0..dim)
                        .map(|column| matrix[row * dim + column] * direction[column])
                        .sum();
                }
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                for index in 0..dim {
                    out[index] = residual[index] / metric[index];
                }
                Ok(())
            },
            &mut scratch,
        )?;
        Ok(OwnedSolution {
            step: result.step.to_vec(),
            predicted_decrease: result.predicted_decrease,
            metric_norm: result.metric_norm,
            iterations: result.iterations,
            residual_norm: result.residual_norm,
            relative_residual: result.relative_residual,
            termination: result.termination,
        })
    }

    fn assert_close(actual: f64, expected: f64, tolerance: f64) {
        let scale = expected.abs().max(actual.abs());
        let bound = if scale == 0.0 { 0.0 } else { tolerance * scale };
        assert!(
            (actual - expected).abs() <= bound,
            "expected {expected:.17e}, got {actual:.17e}"
        );
    }

    const NONNEGATIVE: Option<Bound> = Some(Bound {
        lower: 0.0,
        upper: f64::INFINITY,
    });

    fn run_bounded(
        gradient: &[f64],
        matrix: &[f64],
        radius: f64,
        values: &[f64],
        bounds: &[Option<Bound>],
    ) -> (Vec<f64>, TrustRegionTermination) {
        let dim = gradient.len();
        let metric = vec![1.0; dim];
        let mut scratch = BoundedScratch::default();
        let result = solve_bounded(
            gradient,
            &metric,
            TrustRadius::checked(radius).expect("positive test radius"),
            50,
            1e-12,
            BoxedCoordinates { values, bounds },
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(&dense_apply(matrix, dim, direction));
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        )
        .expect("bounded solve");
        (result.step.to_vec(), result.termination)
    }

    #[test]
    fn a_step_past_a_bound_stops_there_and_minimizes_the_free_coordinates() {
        // Unconstrained minimizer `[-3, 2]`; with `x₀ = 0.5 ≥ 0` the KKT point holds `d₀ = -0.5`
        // and minimizes `d₁`: `-1 - 0.5 + 2 d₁ = 0`.
        let matrix = [2.0, 1.0, 1.0, 2.0];
        let (step, _) = run_bounded(
            &[4.0, -1.0],
            &matrix,
            100.0,
            &[0.5, 1.0],
            &[NONNEGATIVE, None],
        );
        assert_eq!(0.5 + step[0], 0.0);
        assert_close(step[1], 0.75, 1e-12);
        let multiplier = 4.0 + dense_apply(&matrix, 2, &step)[0];
        assert!(multiplier >= 0.0, "multiplier {multiplier}");
    }

    #[test]
    fn a_coordinate_pushed_against_its_bound_stays_on_it() {
        let (step, _) = run_bounded(
            &[1.0, -1.0],
            &[2.0, 1.0, 1.0, 2.0],
            100.0,
            &[0.0, 1.0],
            &[NONNEGATIVE, None],
        );
        assert_eq!(step[0], 0.0);
        assert_close(step[1], 0.5, 1e-12);
    }

    #[test]
    fn a_bounded_step_stays_feasible_and_inside_the_radius() {
        let matrix = [2.0, 1.0, 1.0, 2.0];
        let values = [0.5, 0.25];
        let (step, _) = run_bounded(
            &[4.0, -1.0],
            &matrix,
            0.6,
            &values,
            &[NONNEGATIVE, NONNEGATIVE],
        );
        assert!(
            values
                .iter()
                .zip(&step)
                .all(|(value, step)| value + step >= 0.0)
        );
        assert!(libm::hypot(step[0], step[1]) <= 0.6 * (1.0 + 1e-12));
        let decrease = predicted_decrease(&[4.0, -1.0], &step, &dense_apply(&matrix, 2, &step));
        assert!(decrease.is_some_and(|value| value > 0.0));
    }

    #[test]
    fn inactive_bounds_leave_the_trust_region_step_unchanged() {
        let matrix = [4.0, 1.0, 1.0, 3.0];
        let gradient = [-4.0, -3.0];
        let free = run(&gradient, &[1.0, 1.0], &matrix, 10.0, 50, 1e-12).unwrap();
        let (step, termination) = run_bounded(
            &gradient,
            &matrix,
            10.0,
            &[0.5, 0.5],
            &[NONNEGATIVE, NONNEGATIVE],
        );
        assert_eq!(step, free.step);
        assert_eq!(termination, free.termination);
    }

    /// `solve` with `M⁻¹` applied as the dense `inverse`.
    fn run_with(gradient: &[f64], matrix: &[f64], inverse: &[f64], radius: f64) -> OwnedSolution {
        let dim = gradient.len();
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            gradient,
            TrustRadius::checked(radius).expect("positive test radius"),
            50,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(&dense_apply(matrix, dim, direction));
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(&dense_apply(inverse, dim, residual));
                Ok(())
            },
            &mut scratch,
        )
        .expect("solve");
        OwnedSolution {
            step: result.step.to_vec(),
            predicted_decrease: result.predicted_decrease,
            metric_norm: result.metric_norm,
            iterations: result.iterations,
            residual_norm: result.residual_norm,
            relative_residual: result.relative_residual,
            termination: result.termination,
        }
    }

    fn diagonal_inverse(diagonal: &[f64]) -> Vec<f64> {
        let dim = diagonal.len();
        let mut inverse = vec![0.0; dim * dim];
        for (index, value) in diagonal.iter().enumerate() {
            inverse[index * dim + index] = 1.0 / value;
        }
        inverse
    }

    #[test]
    fn a_preconditioner_norm_reaches_along_a_direction_the_diagonal_norm_caps() {
        // `(1, -1)` has curvature `2(1 - c)` while each coordinate has curvature 1.
        let c = 0.999;
        let matrix = [1.0, c, c, 1.0];
        let scale = 1.0 / (1.0 - c * c);
        let inverse = [scale, -c * scale, -c * scale, scale];
        let gradient = [-1.0, 1.0];
        let radius = 10.0;
        let newton = [1.0 / (1.0 - c), -1.0 / (1.0 - c)];
        let newton_norm = libm::sqrt(2.0 / (1.0 - c));
        let unit = [1.0, 1.0];
        let preconditioned = run_with(&gradient, &matrix, &inverse, radius);
        assert_eq!(preconditioned.termination, TrustRegionTermination::Boundary);
        for (step, newton) in preconditioned.step.iter().zip(newton) {
            assert_close(*step, newton * radius / newton_norm, 1e-10);
        }
        assert_close(preconditioned.metric_norm, radius, 1e-10);
        let diagonal = run(&gradient, &unit, &matrix, radius, 50, 1e-12).unwrap();
        assert!(
            preconditioned.predicted_decrease > 20.0 * diagonal.predicted_decrease,
            "{} vs {}",
            preconditioned.predicted_decrease,
            diagonal.predicted_decrease
        );
    }

    #[test]
    fn the_preconditioner_norm_of_the_step_matches_its_direct_value() {
        let matrix = [
            4.0, 1.0, 0.0, 0.0, 1.0, 3.0, 1.0, 0.0, 0.0, 1.0, 2.0, 1.0, 0.0, 0.0, 1.0, 5.0,
        ];
        let weights = [1.0, 2.0, 0.5, 3.0];
        let inverse = diagonal_inverse(&weights);
        let gradient = [-1.0, 2.0, -3.0, 1.0];
        let direct = |step: &[f64]| {
            libm::sqrt(
                step.iter()
                    .zip(&weights)
                    .map(|(value, weight)| weight * value * value)
                    .sum::<f64>(),
            )
        };
        let interior = run_with(&gradient, &matrix, &inverse, 1e6);
        assert_eq!(interior.termination, TrustRegionTermination::Stationary);
        assert!(interior.iterations >= 3);
        assert_close(interior.metric_norm, direct(&interior.step), 1e-10);
        let radius = 0.5 * interior.metric_norm;
        let boundary = run_with(&gradient, &matrix, &inverse, radius);
        assert_eq!(boundary.termination, TrustRegionTermination::Boundary);
        assert!(boundary.iterations >= 2);
        assert_close(boundary.metric_norm, radius, 1e-10);
        assert_close(direct(&boundary.step), radius, 1e-10);
    }

    #[test]
    fn a_bounded_preconditioner_step_measures_held_coordinates_in_their_diagonal() {
        let matrix = [2.0, 1.0, 1.0, 2.0];
        let held = [9.0, 1.0];
        let weights = [2.0, 4.0];
        let inverse = diagonal_inverse(&weights);
        let values = [0.5, 1.0];
        let bounds = [NONNEGATIVE, None];
        for radius in [1.8, 100.0] {
            let mut scratch = BoundedScratch::default();
            let result = solve_bounded(
                &[4.0, -1.0],
                &held,
                TrustRadius::checked(radius).unwrap(),
                50,
                1e-12,
                BoxedCoordinates {
                    values: &values,
                    bounds: &bounds,
                },
                |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                    out.copy_from_slice(&dense_apply(&matrix, 2, direction));
                    Ok(())
                },
                |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                    out.copy_from_slice(&dense_apply(&inverse, 2, residual));
                    Ok(())
                },
                &mut scratch,
            )
            .expect("bounded solve");
            let step = result.step;
            assert_eq!(values[0] + step[0], 0.0, "radius {radius}");
            let expected = libm::sqrt(held[0] * step[0] * step[0] + weights[1] * step[1] * step[1]);
            assert_close(result.metric_norm, expected, 1e-10);
            assert!(result.metric_norm <= radius * (1.0 + 1e-12));
        }
    }

    #[test]
    fn a_preconditioner_step_whose_held_move_would_spend_the_radius_stops_at_the_bound() {
        // `(1, -1)` is cheap in `M` but holding coordinate 1 at its bound alone costs 20.
        let c = 0.999;
        let matrix = [1.0, c, c, 1.0];
        let scale = 1.0 / (1.0 - c * c);
        let inverse = [scale, -c * scale, -c * scale, scale];
        let gradient = [-1.0, 1.0];
        let values = [0.0, 20.0];
        let bounds = [None, NONNEGATIVE];
        let radius = 10.0;
        let mut scratch = BoundedScratch::default();
        let result = solve_bounded(
            &gradient,
            &[1.0, 1.0],
            TrustRadius::checked(radius).unwrap(),
            50,
            1e-12,
            BoxedCoordinates {
                values: &values,
                bounds: &bounds,
            },
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(&dense_apply(&matrix, 2, direction));
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(&dense_apply(&inverse, 2, residual));
                Ok(())
            },
            &mut scratch,
        )
        .expect("bounded solve");
        let step = result.step.to_vec();
        assert_eq!(values[1] + step[1], 0.0);
        let decrease =
            predicted_decrease(&gradient, &step, &dense_apply(&matrix, 2, &step)).unwrap();
        assert!(decrease > 0.0, "step {step:?} decrease {decrease}");
        let m_norm = libm::sqrt(dot(&step, &dense_apply(&matrix, 2, &step)));
        assert_close(result.metric_norm, m_norm, 1e-10);
        assert!(result.metric_norm <= radius);
    }

    #[test]
    fn the_preconditioned_cauchy_ray_follows_the_preconditioned_gradient() {
        let gradient = [1.0, 1.0];
        let preconditioned = [0.25, 1.0];
        let hessian_preconditioned = preconditioned;
        let ray =
            CauchyRay::preconditioned(&gradient, &preconditioned, &hessian_preconditioned).unwrap();
        let minimizer = 1.25 / 1.0625;
        let long = ray
            .step_length(TrustRadius::checked(100.0).unwrap())
            .unwrap();
        assert_close(long, minimizer, 1e-15);
        let short = ray.step_length(TrustRadius::checked(0.5).unwrap()).unwrap();
        assert_close(short, 0.5 / libm::sqrt(1.25), 1e-15);
        assert_close(ray.metric_length(short), 0.5, 1e-15);
    }

    #[test]
    fn no_free_gradient_is_a_zero_gradient_step() {
        let (step, termination) = run_bounded(
            &[1.0, 0.0],
            &[2.0, 0.0, 0.0, 2.0],
            1.0,
            &[0.0, 1.0],
            &[NONNEGATIVE, None],
        );
        assert_eq!(termination, TrustRegionTermination::ZeroGradient);
        assert_eq!(step, [0.0, 0.0]);
    }

    #[test]
    fn spd_interior_step_matches_the_dense_minimizer() {
        let matrix = [4.0, 1.0, 1.0, 3.0];
        let gradient = [-4.0, -3.0];
        let result = run(&gradient, &[1.0, 1.0], &matrix, 10.0, 10, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Stationary);
        assert_close(result.step[0], 9.0 / 11.0, 1e-10);
        assert_close(result.step[1], 8.0 / 11.0, 1e-10);
        assert_close(result.predicted_decrease, 30.0 / 11.0, 1e-10);
        let expected_norm = libm::hypot(9.0 / 11.0, 8.0 / 11.0);
        assert_close(result.metric_norm, expected_norm, 1e-10);
        assert!(result.relative_residual <= 1e-10);
    }

    #[test]
    fn boundary_step_lands_on_the_metric_boundary() {
        let matrix = [1.0, 0.0, 0.0, 1.0];
        let gradient = [-1.0, 0.0];
        let result = run(&gradient, &[1.0, 1.0], &matrix, 0.5, 10, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        assert_close(result.step[0], 0.5, 1e-12);
        assert_close(result.step[1], 0.0, 1e-12);
        assert_close(result.metric_norm, 0.5, 1e-12);
        assert_close(result.predicted_decrease, 0.375, 1e-12);
        assert!(result.relative_residual > 0.4);
    }

    #[test]
    fn negative_curvature_takes_the_boundary_with_a_real_decrease() {
        let matrix = [1.0, 0.0, 0.0, -1.0];
        let gradient = [0.0, 1.0];
        let result = run(&gradient, &[1.0, 1.0], &matrix, 2.0, 10, 1e-12).unwrap();
        assert_eq!(
            result.termination,
            TrustRegionTermination::NegativeCurvature
        );
        assert_close(result.step[0], 0.0, 1e-12);
        assert_close(result.step[1], -2.0, 1e-12);
        assert_close(result.metric_norm, 2.0, 1e-12);
        assert_close(result.predicted_decrease, 4.0, 1e-12);
        assert!(result.relative_residual > 1.0);
    }

    #[test]
    fn indefinite_curvature_terminates_on_the_boundary_after_a_positive_first_step() {
        let matrix = [1.0, 0.0, 0.0, -1.0];
        let gradient = [1.0, 0.1];
        let result = run(&gradient, &[1.0, 1.0], &matrix, 100.0, 10, 1e-12).unwrap();
        assert_eq!(
            result.termination,
            TrustRegionTermination::NegativeCurvature
        );
        assert_close(result.metric_norm, 100.0, 1e-10);
        assert!(result.predicted_decrease > 0.0);
        let hessian_step = dense_apply(&matrix, 2, &result.step);
        let decrease = predicted_decrease(&gradient, &result.step, &hessian_step).unwrap();
        assert_close(result.predicted_decrease, decrease, 1e-10);
    }

    #[test]
    fn zero_gradient_returns_the_zero_step_without_certifying_a_minimum() {
        let matrix = [1.0, 0.0, 0.0, -1.0];
        let result = run(&[0.0, 0.0], &[1.0, 1.0], &matrix, 1.0, 10, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::ZeroGradient);
        assert_eq!(result.step, vec![0.0, 0.0]);
        assert_eq!(result.predicted_decrease, 0.0);
        assert_eq!(result.metric_norm, 0.0);
        assert_eq!(result.iterations, 0);
        assert_eq!(result.residual_norm, 0.0);
        assert_eq!(result.relative_residual, 0.0);
    }

    #[test]
    fn anisotropic_metric_interior_step_uses_the_d_metric() {
        let matrix = [1.0, 0.0, 0.0, 1.0];
        let gradient = [-1.0, -1.0];
        let metric = [4.0, 1.0];
        let result = run(&gradient, &metric, &matrix, 10.0, 10, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Stationary);
        assert_close(result.step[0], 1.0, 1e-12);
        assert_close(result.step[1], 1.0, 1e-12);
        assert_close(result.metric_norm, 5.0_f64.sqrt(), 1e-12);
        assert_close(result.predicted_decrease, 1.0, 1e-12);
    }

    #[test]
    fn anisotropic_metric_boundary_uses_the_d_norm() {
        let matrix = [1.0, 0.0, 0.0, 1.0];
        let gradient = [-1.0, -1.0];
        let metric = [4.0, 1.0];
        let radius = 1.0;
        let result = run(&gradient, &metric, &matrix, radius, 10, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        let p = [0.25, 1.0];
        let pp = metric[0] * p[0] * p[0] + metric[1] * p[1] * p[1];
        let tau = (radius * radius / pp).sqrt();
        let expected = [tau * p[0], tau * p[1]];
        assert_close(result.step[0], expected[0], 1e-10);
        assert_close(result.step[1], expected[1], 1e-10);
        assert_close(result.metric_norm, radius, 1e-10);
        let expected_decrease = -(gradient[0] * expected[0]
            + gradient[1] * expected[1]
            + 0.5 * (expected[0] * expected[0] + expected[1] * expected[1]));
        assert_close(result.predicted_decrease, expected_decrease, 1e-10);
    }

    #[test]
    fn the_interior_minimizer_does_not_depend_on_the_preconditioner() {
        let matrix = [4.0, 1.0, 1.0, 3.0];
        let gradient = [-4.0, -3.0];
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &gradient,
            TrustRadius::checked(10.0).unwrap(),
            10,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out[0] = matrix[0] * direction[0] + matrix[1] * direction[1];
                out[1] = matrix[2] * direction[0] + matrix[3] * direction[1];
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out[0] = 2.0 * residual[0];
                out[1] = 0.5 * residual[1];
                Ok(())
            },
            &mut scratch,
        )
        .unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Stationary);
        assert_close(result.step[0], 9.0 / 11.0, 1e-10);
        assert_close(result.step[1], 8.0 / 11.0, 1e-10);
    }

    #[test]
    fn hessian_product_failure_is_reported_with_its_type() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0, -1.0],
            TrustRadius::checked(1.0).unwrap(),
            4,
            1e-12,
            |_: &[f64], _: &mut [f64]| -> Result<(), CallbackError> { Err(CallbackError::Failed) },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::Hessian(CallbackError::Failed))
        ));
    }

    #[test]
    fn preconditioner_failure_is_reported_with_its_type() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0, -1.0],
            TrustRadius::checked(1.0).unwrap(),
            4,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |_: &[f64], _: &mut [f64]| -> Result<(), CallbackError> { Err(CallbackError::Failed) },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::Preconditioner(CallbackError::Failed))
        ));
    }

    #[test]
    fn nonfinite_hessian_product_is_a_failure() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0, -1.0],
            TrustRadius::checked(1.0).unwrap(),
            4,
            1e-12,
            |_: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out[0] = f64::NAN;
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(result, Err(TrustRegionError::Nonfinite)));
    }

    #[test]
    fn nonpositive_preconditioned_residual_is_rejected() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0, -1.0],
            TrustRadius::checked(1.0).unwrap(),
            4,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |_: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.fill(0.0);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::InvalidPreconditioner)
        ));
    }

    #[test]
    fn work_limit_is_an_explicit_failure() {
        let matrix = [1.0, 0.0, 0.0, 2.0];
        let gradient = [-1.0, -1.0];
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &gradient,
            TrustRadius::checked(10.0).unwrap(),
            1,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out[0] = matrix[0] * direction[0] + matrix[1] * direction[1];
                out[1] = matrix[2] * direction[0] + matrix[3] * direction[1];
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::WorkLimit { iterations: 1 })
        ));
    }

    #[test]
    fn zero_work_limit_fails_before_any_product() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0],
            TrustRadius::checked(1.0).unwrap(),
            0,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::WorkLimit { iterations: 0 })
        ));
    }

    /// [`solve_bounded`] on `H = I` with an identity preconditioner and unbounded coordinates.
    fn run_unbounded(
        gradient: &[f64],
        held_metric: &[f64],
    ) -> Result<Vec<f64>, TrustRegionError<CallbackError, CallbackError>> {
        let values = vec![0.0; gradient.len()];
        let bounds = vec![None; gradient.len()];
        let mut scratch = BoundedScratch::default();
        solve_bounded(
            gradient,
            held_metric,
            TrustRadius::checked(1.0).unwrap(),
            4,
            1e-12,
            BoxedCoordinates {
                values: &values,
                bounds: &bounds,
            },
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        )
        .map(|solution| solution.step.to_vec())
    }

    #[test]
    fn invalid_held_metric_is_rejected_before_solving() {
        let cases = [
            ([1.0, 0.0], 1usize),
            ([1.0, -1.0], 1),
            ([1.0, f64::NAN], 1),
            ([1.0, f64::INFINITY], 1),
        ];
        for (metric, index) in cases {
            assert!(matches!(
                run_unbounded(&[-1.0, -1.0], &metric),
                Err(TrustRegionError::InvalidMetric { index: found }) if found == index
            ));
        }
    }

    #[test]
    fn held_metric_dimension_mismatch_is_rejected() {
        assert!(matches!(
            run_unbounded(&[-1.0, -1.0], &[1.0]),
            Err(TrustRegionError::DimensionMismatch {
                gradient: 2,
                metric: 1
            })
        ));
    }

    #[test]
    fn invalid_tolerance_is_rejected() {
        for tolerance in [f64::NAN, -0.1, 1.0, f64::INFINITY] {
            let mut scratch = TrustRegionScratch::new();
            let result = solve(
                &[-1.0],
                TrustRadius::checked(1.0).unwrap(),
                4,
                tolerance,
                |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                    out.copy_from_slice(direction);
                    Ok(())
                },
                |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                    out.copy_from_slice(residual);
                    Ok(())
                },
                &mut scratch,
            );
            assert!(matches!(
                result,
                Err(TrustRegionError::InvalidTolerance { .. })
            ));
        }
    }

    #[test]
    fn boundary_root_survives_extreme_metric_scales() {
        let metric = [1e-300, 1e300];
        let matrix = [1e-300, 0.0, 0.0, 1e-300];
        let gradient = [-1e-150, -1e150];
        let result = run(&gradient, &metric, &matrix, 1.0, 4, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        let expected = 1.0 / 2.0_f64.sqrt();
        assert_close(result.step[0], expected * 1e150, 1e-10);
        assert_close(result.step[1], expected * 1e-150, 1e-10);
        assert_close(result.metric_norm, 1.0, 1e-10);
        let hessian_step = dense_apply(&matrix, 2, &result.step);
        let decrease = predicted_decrease(&gradient, &result.step, &hessian_step).unwrap();
        assert_close(result.predicted_decrease, decrease, 1e-10);
        assert!(result.predicted_decrease > 1.0);
    }

    #[test]
    fn boundary_root_handles_a_tiny_radius() {
        let matrix = [1.0, 0.0, 0.0, 1.0];
        let gradient = [-1.0, -1.0];
        let radius = 1e-300;
        let result = run(&gradient, &[1.0, 1.0], &matrix, radius, 4, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        assert_close(result.metric_norm, radius, 1e-10);
        assert!(result.step[0] > 0.0 && result.step[0].is_finite());
        assert!(result.predicted_decrease > 0.0);
    }

    #[test]
    fn boundary_root_handles_large_vectors_without_overflow() {
        let matrix = [1.0, 0.0, 0.0, 1.0];
        let gradient = [-1e150, -1e150];
        let radius = 1e149;
        let result = run(&gradient, &[1.0, 1.0], &matrix, radius, 4, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        assert_close(result.metric_norm, radius, 1e-10);
        assert!(result.step[0].is_finite() && result.step[1].is_finite());
        assert!(result.predicted_decrease > 0.0);
    }

    #[test]
    fn stale_accumulated_residual_does_not_report_stationary() {
        let matrix = [1.0, 1.0, 1.0, 1.0 + f64::EPSILON];
        let gradient = [3.0, 0.0];
        match run(&gradient, &[1.0, 1.0], &matrix, 1e17, 20, 1e-12) {
            Ok(solution) => {
                let hessian_step = dense_apply(&matrix, 2, &solution.step);
                let residual = [gradient[0] + hessian_step[0], gradient[1] + hessian_step[1]];
                let residual_norm = libm::hypot(residual[0], residual[1]);
                assert_close(solution.residual_norm, residual_norm, 1e-10);
                let decrease =
                    predicted_decrease(&gradient, &solution.step, &hessian_step).unwrap();
                assert_close(solution.predicted_decrease, decrease, 1e-10);
                if solution.termination == TrustRegionTermination::Stationary {
                    assert!(solution.relative_residual <= 1e-12 + 1e-15);
                }
            }
            Err(TrustRegionError::WorkLimit { .. }) => {}
            Err(error) => panic!("unexpected solver failure: {error:?}"),
        }
    }

    #[test]
    fn boundary_coefficient_underflow_does_not_return_a_zero_step() {
        let matrix = [1.0];
        let gradient = [-1e150];
        let radius = 1e-300;
        let result = run(&gradient, &[1.0], &matrix, radius, 4, 1e-12).unwrap();
        assert_eq!(result.termination, TrustRegionTermination::Boundary);
        assert_close(result.step[0], radius, 1e-10);
        assert_close(result.metric_norm, radius, 1e-10);
        assert!(result.predicted_decrease > 0.0);
    }

    #[test]
    fn negative_curvature_chooses_the_lower_boundary_endpoint() {
        // The first step is `d = (-5, -5/2)`, then `p = (-15, -15)` has curvature -225; the
        // boundary roots along `p` are `1/3` and `-5/6`, and `-5/6` has the lower model value.
        let matrix = [1.0, 0.0, 0.0, -2.0];
        let gradient = [2.0, 1.0];
        let radius = 12.5;
        let result = run(&gradient, &[1.0, 1.0], &matrix, radius, 10, 1e-12).unwrap();
        assert_eq!(
            result.termination,
            TrustRegionTermination::NegativeCurvature
        );
        assert_close(result.step[0], 7.5, 1e-10);
        assert_close(result.step[1], 10.0, 1e-10);
        assert_close(result.metric_norm, radius, 1e-10);
        assert_close(result.predicted_decrease, 375.0 / 8.0, 1e-10);
    }

    #[test]
    fn a_subnormal_gradient_is_not_accepted_at_zero_budget() {
        let gradient = [libm::scalbn(1.0, -537)];
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &gradient,
            TrustRadius::checked(1.0).unwrap(),
            0,
            0.9,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::WorkLimit { iterations: 0 })
        ));
    }

    #[test]
    fn boundary_termination_charges_the_diagnostic_product() {
        let mut scratch = TrustRegionScratch::new();
        let result = solve(
            &[-1.0, 0.0],
            TrustRadius::checked(0.5).unwrap(),
            1,
            1e-12,
            |direction: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(direction);
                Ok(())
            },
            |residual: &[f64], out: &mut [f64]| -> Result<(), CallbackError> {
                out.copy_from_slice(residual);
                Ok(())
            },
            &mut scratch,
        );
        assert!(matches!(
            result,
            Err(TrustRegionError::WorkLimit { iterations: 1 })
        ));
    }

    #[test]
    fn predicted_decrease_reports_the_quadratic_reduction() {
        let gradient = [-1.0, -2.0];
        let step = [0.5, 0.25];
        let hessian_step = [0.5, 0.25];
        let value = predicted_decrease(&gradient, &step, &hessian_step).unwrap();
        let expected = -((gradient[0] * step[0] + gradient[1] * step[1])
            + 0.5 * (step[0] * hessian_step[0] + step[1] * hessian_step[1]));
        assert_close(value, expected, 1e-15);
    }

    #[test]
    fn trust_radius_shrink_and_expand_cannot_produce_invalid_values() {
        let radius = TrustRadius::checked(4.0).unwrap();
        assert_eq!(radius.shrink(0.5).map(TrustRadius::get), Some(2.0));
        assert_eq!(radius.expand(2.0).map(TrustRadius::get), Some(8.0));
        assert_eq!(radius.shrink(0.0), None);
        assert_eq!(radius.shrink(1.0), None);
        assert_eq!(radius.shrink(-0.5), None);
        assert_eq!(radius.shrink(f64::NAN), None);
        assert_eq!(radius.expand(1.0), None);
        assert_eq!(radius.expand(0.5), None);
        assert_eq!(radius.expand(f64::INFINITY), None);
        let largest = TrustRadius::checked(f64::MAX).unwrap();
        assert_eq!(largest.expand(2.0), None);
    }

    #[test]
    fn trust_radius_serde_roundtrip_validates_positive_finite_values() {
        let radius = TrustRadius::checked(2.5).unwrap();
        let text = serde_json::to_string(&radius).unwrap();
        let decoded: TrustRadius = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, radius);
        for invalid in ["0.0", "-1.0", "null"] {
            assert!(serde_json::from_str::<TrustRadius>(invalid).is_err());
        }
    }

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct SavedState {
        #[serde(default = "unit_radius")]
        radius: TrustRadius,
        theta: Vec<f64>,
    }

    fn unit_radius() -> TrustRadius {
        TrustRadius::checked(1.0).unwrap()
    }

    #[test]
    fn saved_state_roundtrips_the_trust_radius_and_rejects_invalid_values() {
        let state = SavedState {
            radius: TrustRadius::checked(0.25).unwrap(),
            theta: vec![1.0, -2.0],
        };
        let text = serde_json::to_string(&state).unwrap();
        let decoded: SavedState = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, state);
        let missing: SavedState = serde_json::from_str(r#"{"theta":[1.0]}"#).unwrap();
        assert_eq!(missing.radius, unit_radius());
        let invalid = serde_json::from_str::<SavedState>(r#"{"radius":0.0,"theta":[]}"#);
        assert!(invalid.is_err());
    }
}
