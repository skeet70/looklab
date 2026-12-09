// SPDX-License-Identifier: AGPL-3.0-or-later
//! How one stored output enters the likelihood (docs/02 §4.1): a point observation, a
//! quantization interval, or a channel censored at an encoding bound.
//!
//! A slab observation splits the residual frame into an interval direction `u`, `d` observed
//! directions orthogonal to it and `2 − d` marginalized directions. Under the spherical
//! Student-t noise model the observed directions have the `d`-variate marginal and `u` has the
//! conditional `t_{ν+d}` with scale `s² = (νσ² + |r_O|²)/(ν + d)` (Kotz & Nadarajah,
//! *Multivariate t Distributions*, 2004, §1.11), so the term is
//! `((ν+d)/2)·ln(1 + |r_O|²/(νσ²)) + d·ln σ − ln P(a < T_{ν+d} < b)` with
//! `a = (A − u·r)/s`, `b = (B − u·r)/s`.
//!
//! The joint positive-part observed data GN convention uses Euclidean CAM16-UCS
//! residual coordinates (1 ΔE per unit) and natural log σ. The signed observed
//! NLL Hessian is spectrally clipped before weighting or model pullback.

use looklab_color::{Mat3, Rgb, RgbSpace, Xyz};
use looklab_model::solve::ucs_of_xyz;

use crate::predict::{EvalOutput, Jac};
use crate::student_t::StudentT;

/// Largest quantization variance, as a fraction of the reference noise variance, at which a
/// sample stays a point observation.
pub(crate) const POINT_VARIANCE_FRACTION: f64 = 1e-3;

const REFERENCE_CLIP: f64 = 0.005;

/// Encoding bound a stored output channel sits at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum ChannelBound {
    Floor,
    Ceiling,
}

impl ChannelBound {
    fn code(self) -> f64 {
        match self {
            Self::Floor => 0.0,
            Self::Ceiling => 1.0,
        }
    }
}

/// Per-channel bound of a stored output. Prep stores the decoded code value, so a channel
/// whose whole footprint sat at code 0 or 255 holds exactly `decode(0)` or `decode(1)`.
pub(crate) fn channel_bounds(out: [f32; 3], space: RgbSpace) -> [Option<ChannelBound>; 3] {
    let floor = space.decode(0.0) as f32;
    let ceiling = space.decode(1.0) as f32;
    out.map(|value| {
        if value == floor {
            Some(ChannelBound::Floor)
        } else if value == ceiling {
            Some(ChannelBound::Ceiling)
        } else {
            None
        }
    })
}

/// How a sample's stored output enters the likelihood.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum Observation {
    Point,
    Slab(Box<Slab>),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ObservationKind {
    Point,
    Interval,
    CensoredBlack,
    CensoredOther,
}

impl Observation {
    /// Builds the observation of `out` (linear `space` RGB).
    /// `reference_sigma` decides when a quantization interval differs from a point.
    pub(crate) fn of(out: [f32; 3], space: RgbSpace, reference_sigma: f64) -> Self {
        let bounds = channel_bounds(out, space);
        let rgb = out.map(f64::from);
        if bounds.iter().any(Option::is_some) {
            return Slab::censored(rgb, bounds, space)
                .map_or(Self::Point, |slab| Self::Slab(Box::new(slab)));
        }
        Slab::interval(rgb, space, reference_sigma)
            .map_or(Self::Point, |slab| Self::Slab(Box::new(slab)))
    }

    pub(crate) fn slab(&self) -> Option<&Slab> {
        match self {
            Self::Point => None,
            Self::Slab(slab) => Some(slab),
        }
    }

    /// At least one channel is censored at an encoding bound.
    pub(crate) fn censored(&self) -> bool {
        self.slab().is_some_and(|slab| slab.upper == f64::INFINITY)
    }

    pub(crate) fn kind(&self) -> ObservationKind {
        match self {
            Self::Point => ObservationKind::Point,
            Self::Slab(slab) if slab.upper.is_finite() => ObservationKind::Interval,
            Self::Slab(slab) if slab.observed_dims == 0 && slab.u == [-1.0, 0.0, 0.0] => {
                ObservationKind::CensoredBlack
            }
            Self::Slab(_) => ObservationKind::CensoredOther,
        }
    }
}

/// Interval observation along one residual direction.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct Slab {
    u: [f64; 3],
    observed: [[f64; 3]; 2],
    observed_dims: usize,
    /// Interval ends along `u`, relative to the target; infinite for a censored side.
    lower: f64,
    upper: f64,
}

impl Slab {
    fn censored(rgb: [f64; 3], bounds: [Option<ChannelBound>; 3], space: RgbSpace) -> Option<Self> {
        let target = ucs_array(space.rgb_linear_to_xyz(Rgb::from_array(rgb)));
        let mut point = rgb;
        for (channel, bound) in bounds.iter().enumerate() {
            if let Some(bound) = bound {
                point[channel] = looklab_model::clip::soft_clip(bound.code(), REFERENCE_CLIP);
            }
        }
        let bound_offset = sub(
            ucs_array(space.rgb_linear_to_xyz(Rgb::from_array(point))),
            target,
        );
        if let [Some(bound), Some(second), Some(third)] = bounds
            && bound == second
            && bound == third
        {
            // The bound point is achromatic, where a′b′ has no derivative; the orthant's
            // diagonal maps to the J′ axis.
            let sign = match bound {
                ChannelBound::Floor => -1.0,
                ChannelBound::Ceiling => 1.0,
            };
            return Some(Slab {
                u: [sign, 0.0, 0.0],
                observed: [[0.0; 3]; 2],
                observed_dims: 0,
                lower: sign * bound_offset[0],
                upper: f64::INFINITY,
            });
        }
        let (_, jacobian) =
            looklab_model::look::ucs_xyz_jacobian(space.rgb_linear_to_xyz(Rgb::from_array(point)));
        let to_xyz = space.to_xyz_matrix();
        let mut direction = [0.0_f64; 3];
        let mut censored: Vec<[f64; 3]> = Vec::new();
        for (channel, bound) in bounds.iter().enumerate() {
            let Some(bound) = bound else {
                continue;
            };
            let along = unit(channel_direction(&jacobian, &to_xyz, channel))?;
            let sign = match bound {
                ChannelBound::Floor => -1.0,
                ChannelBound::Ceiling => 1.0,
            };
            for axis in 0..3 {
                direction[axis] += sign * along[axis];
            }
            censored.push(along);
        }
        let u = unit(direction)?;
        let (observed, observed_dims) = match censored.as_slice() {
            [_] => (complement(u), 2),
            [first, second] => ([unit(cross(*first, *second))?, [0.0; 3]], 1),
            _ => ([[0.0; 3]; 2], 0),
        };
        Some(Slab {
            u,
            observed,
            observed_dims,
            lower: along(u, bound_offset),
            upper: f64::INFINITY,
        })
    }
}

impl Slab {
    /// The quantization slab of an interior sample, or `None` when its interval variance is at
    /// most [`POINT_VARIANCE_FRACTION`] of `reference_sigma²`.
    ///
    /// Each channel's code interval is `[decode(e − ½/255), decode(e + ½/255)]` around its
    /// encoded value `e`. The slab runs along the image of the box diagonal and spans the box's
    /// extent there; the orthogonal directions are observed at the target.
    fn interval(rgb: [f64; 3], space: RgbSpace, reference_sigma: f64) -> Option<Self> {
        if rgb.iter().any(|value| *value <= 0.0 || *value >= 1.0) {
            return None;
        }
        let (_, jacobian) =
            looklab_model::look::ucs_xyz_jacobian(space.rgb_linear_to_xyz(Rgb::from_array(rgb)));
        let to_xyz = space.to_xyz_matrix();
        let mut steps = [[0.0_f64; 2]; 3];
        let mut directions = [[0.0_f64; 3]; 3];
        let mut diagonal = [0.0_f64; 3];
        for channel in 0..3 {
            let code = space.encode(rgb[channel]) * 255.0;
            let low = space.decode(((code - 0.5) / 255.0).max(0.0));
            let high = space.decode(((code + 0.5) / 255.0).min(1.0));
            steps[channel] = [low - rgb[channel], high - rgb[channel]];
            directions[channel] = channel_direction(&jacobian, &to_xyz, channel);
            for axis in 0..3 {
                diagonal[axis] += directions[channel][axis] * (high - low);
            }
        }
        let u = if rgb[0] == rgb[1] && rgb[0] == rgb[2] {
            // The sample is achromatic, where a′b′ has no derivative; the diagonal of its code
            // box maps to the J′ axis.
            [1.0, 0.0, 0.0]
        } else {
            unit(diagonal)?
        };
        let mut lower = 0.0;
        let mut upper = 0.0;
        for channel in 0..3 {
            let along = along(u, directions[channel]);
            let ends = [along * steps[channel][0], along * steps[channel][1]];
            lower += ends[0].min(ends[1]);
            upper += ends[0].max(ends[1]);
        }
        let width = upper - lower;
        if !(width.is_finite()
            && width * width / 12.0 > POINT_VARIANCE_FRACTION * reference_sigma * reference_sigma)
        {
            return None;
        }
        Some(Self {
            u,
            observed: complement(u),
            observed_dims: 2,
            lower,
            upper,
        })
    }

    #[cfg(test)]
    pub(crate) fn direction(&self) -> [f64; 3] {
        self.u
    }

    fn scalars(&self, residual: [f64; 3]) -> (f64, f64, [f64; 3]) {
        let along = dot(self.u, residual);
        let mut observed = [0.0_f64; 3];
        let mut squared = 0.0;
        for basis in &self.observed[..self.observed_dims] {
            let component = dot(*basis, residual);
            squared += component * component;
            for axis in 0..3 {
                observed[axis] += component * basis[axis];
            }
        }
        (along, squared, observed)
    }

    /// The scalars the σ update needs.
    pub(crate) fn sigma_sample(&self, weight: f64, residual: [f64; 3]) -> SlabSigma {
        let (along, squared, _) = self.scalars(residual);
        SlabSigma {
            weight,
            along,
            squared,
            lower: self.lower,
            upper: self.upper,
            observed_dims: self.observed_dims,
        }
    }

    /// Value, residual gradient and exact residual Hessian.
    pub(crate) fn term(&self, residual: [f64; 3], sigma: f64, nu: f64) -> SlabTerm {
        let (along, squared, observed) = self.scalars(residual);
        let core = Core::new(
            along,
            squared,
            self.lower,
            self.upper,
            self.observed_dims,
            sigma,
            nu,
        );
        let u = self.u;
        let mut gradient = [0.0_f64; 3];
        let mut hessian = [[0.0_f64; 3]; 3];
        for i in 0..3 {
            gradient[i] = core.l_m * u[i] + 2.0 * core.l_q * observed[i];
            for j in 0..3 {
                hessian[i][j] = core.l_mm * u[i] * u[j]
                    + 2.0 * core.l_mq * (u[i] * observed[j] + observed[i] * u[j])
                    + 4.0 * core.l_qq * observed[i] * observed[j];
            }
        }
        for basis in &self.observed[..self.observed_dims] {
            for i in 0..3 {
                for j in 0..3 {
                    hessian[i][j] += 2.0 * core.l_q * basis[i] * basis[j];
                }
            }
        }
        SlabTerm {
            value: core.value,
            gradient,
            hessian,
        }
    }

    /// Orthonormal basis of the directions the term depends on: `u`, then the observed ones.
    fn basis(&self) -> ([[f64; 3]; 3], usize) {
        let mut basis = [[0.0_f64; 3]; 3];
        basis[0] = self.u;
        basis[1] = self.observed[0];
        basis[2] = self.observed[1];
        (basis, 1 + self.observed_dims)
    }
}

/// [`Slab::term`] output; `value` includes the `ln σ` normalization.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlabTerm {
    pub value: f64,
    pub gradient: [f64; 3],
    pub hessian: [[f64; 3]; 3],
}

/// A slab sample's contribution to the per-contributor σ update.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlabSigma {
    weight: f64,
    along: f64,
    squared: f64,
    lower: f64,
    upper: f64,
    observed_dims: usize,
}

impl SlabSigma {
    /// Weighted `d(term)/d ln σ`.
    pub(crate) fn d_log_sigma(&self, sigma: f64, nu: f64) -> f64 {
        self.weight
            * Core::new(
                self.along,
                self.squared,
                self.lower,
                self.upper,
                self.observed_dims,
                sigma,
                nu,
            )
            .d_log_sigma
    }
}

/// One sample's contribution to the per-contributor σ update.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SigmaSample {
    Point { weight: f64, squared: f64 },
    Slab(SlabSigma),
}

impl SigmaSample {
    /// Weighted `d(term)/d ln σ` at `ln σ = log_sigma`.
    pub(crate) fn d_log_sigma(&self, log_sigma: f64, nu: f64) -> f64 {
        match self {
            Self::Point { weight, squared } => {
                let u = squared / (nu * libm::exp(2.0 * log_sigma));
                weight * (3.0 - (nu + 3.0) * u / (1.0 + u))
            }
            Self::Slab(slab) => slab.d_log_sigma(libm::exp(log_sigma), nu),
        }
    }
}

/// The slab term as a function of `m = u·r` and `Q = |r_O|²`, with its derivatives.
struct Core {
    value: f64,
    l_m: f64,
    l_q: f64,
    l_mm: f64,
    l_mq: f64,
    l_qq: f64,
    d_log_sigma: f64,
}

impl Core {
    fn new(
        along: f64,
        squared: f64,
        lower: f64,
        upper: f64,
        observed_dims: usize,
        sigma: f64,
        nu: f64,
    ) -> Self {
        let d = observed_dims as f64;
        let nup = nu + d;
        let dist = StudentT::new(nup);
        let variance = nu * sigma * sigma + squared;
        let s = (variance / nup).sqrt();
        let a = (lower - along) / s;
        let b = (upper - along) / s;
        let log_p = dist.log_interval(a, b);
        let finite = lower.is_finite() && upper.is_finite();
        // `ln(B − A) + ln c_{ν+d} + ½ ln((ν+d)/ν)` makes a vanishing interval the point term.
        let normalization = if finite {
            libm::log(upper - lower) + dist.log_norm() + 0.5 * libm::log(nup / nu)
        } else {
            0.0
        };
        let value = 0.5 * nup * libm::log1p(squared / (nu * sigma * sigma)) + d * libm::log(sigma)
            - log_p
            + normalization;
        // `L = −ln P(a, b)`: `L_a = f(a)/P`, `L_b = −f(b)/P`.
        let ratio = |t: f64| {
            if t.is_finite() {
                libm::exp(dist.log_density(t) - log_p)
            } else {
                0.0
            }
        };
        let fa = ratio(a);
        let fb = ratio(b);
        let l_a = fa;
        let l_b = -fb;
        let l_aa = if a.is_finite() {
            fa * dist.score(a) + fa * fa
        } else {
            0.0
        };
        let l_bb = if b.is_finite() {
            -fb * dist.score(b) + fb * fb
        } else {
            0.0
        };
        let l_ab = -fa * fb;
        // Endpoint-weighted sums; an infinite end contributes zero in the limit.
        let times = |t: f64, value: f64| if t.is_finite() { t * value } else { 0.0 };
        let a_la = times(a, l_a);
        let b_lb = times(b, l_b);
        let a_side = times(a, l_aa + l_ab);
        let b_side = times(b, l_ab + l_bb);
        let second_moment =
            times(a, times(a, l_aa)) + 2.0 * times(a, times(b, l_ab)) + times(b, times(b, l_bb));
        let l_s = -(a_la + b_lb) / s;
        let l_ss = (2.0 * (a_la + b_lb) + second_moment) / (s * s);
        let s_q = 1.0 / (2.0 * nup * s);
        let s_sigma = nu * sigma / (nup * s);
        let l_m = -(l_a + l_b) / s;
        let l_q = 0.5 * nup / variance + l_s * s_q;
        let l_mm = (l_aa + 2.0 * l_ab + l_bb) / (s * s);
        let l_mq = s_q / (s * s) * (a_side + b_side + l_a + l_b);
        let l_qq = -0.5 * nup / (variance * variance) + l_ss * s_q * s_q - l_s * s_q * s_q / s;
        let n_sigma = -nup * squared / (sigma * variance) + d / sigma;
        let d_log_sigma = sigma * (n_sigma + l_s * s_sigma);
        Self {
            value,
            l_m,
            l_q,
            l_mm,
            l_mq,
            l_qq,
            d_log_sigma,
        }
    }
}

/// Unweighted joint positive-part observed data factor and exact NLL gradient.
pub(crate) struct DataInformation {
    pub factor: [[f64; 4]; 4],
    pub score: [f64; 4],
}

/// Joint positive-part observed data GN factor in fixed Euclidean row coordinates:
/// residual CAM16-UCS components in units of 1 ΔE, and natural log σ. Rows are
/// unweighted; the spectral positive part is taken before any model pullback.
/// With pinned σ, restrict the signed Hessian to mean coordinates before clipping.
pub(crate) fn point_data_information(
    residual: [f64; 3],
    sigma: f64,
    nu: f64,
    free_scale: bool,
) -> Option<DataInformation> {
    let (hessian, score) = point_data_derivatives(residual, sigma, nu);
    positive_data_information(hessian, score, free_scale)
}

fn point_data_derivatives(residual: [f64; 3], sigma: f64, nu: f64) -> ([[f64; 4]; 4], [f64; 4]) {
    let k = nu * sigma * sigma;
    let q = dot(residual, residual);
    let variance = k + q;
    let alpha = (nu + 3.0) / variance;
    // L = (ν+3)/2 ln(k+Q) − ν ln σ + constant.
    let mut h = [[0.0; 4]; 4];
    for i in 0..3 {
        for j in 0..3 {
            h[i][j] = if i == j { alpha } else { 0.0 }
                - 2.0 * alpha * (residual[i] * residual[j] / variance);
        }
        h[i][3] = -2.0 * alpha * (k / variance) * residual[i];
        h[3][i] = h[i][3];
    }
    h[3][3] = 2.0 * alpha * (k / variance) * q;
    let score = [
        alpha * residual[0],
        alpha * residual[1],
        alpha * residual[2],
        3.0 - alpha * q,
    ];
    (h, score)
}

impl Slab {
    /// Same fixed-unit convention as [`point_data_information`], for the actual
    /// finite interval or one-sided event. Marginalized axes are not observed.
    pub(crate) fn data_information(
        &self,
        residual: [f64; 3],
        sigma: f64,
        nu: f64,
        free_scale: bool,
    ) -> Option<DataInformation> {
        let (hessian, score) = self.data_derivatives_in_basis(residual, sigma, nu);
        let local = positive_data_information(hessian, score, free_scale)?;
        let (basis, n) = self.basis();
        // Spectral clipping in the orthonormal observed subspace is equivalent to
        // clipping in all four Euclidean coordinates, including the exact nullspace.
        let to_ucs = |row: [f64; 4]| {
            let mut result = [0.0; 4];
            for i in 0..3 {
                result[i] = (0..n).map(|j| row[j] * basis[j][i]).sum();
            }
            result[3] = row[3];
            result
        };
        let factor = local.factor.map(to_ucs);
        let score = to_ucs(local.score);
        score
            .iter()
            .all(|v| v.is_finite())
            .then_some(DataInformation { factor, score })
    }

    /// Signed joint Hessian and gradient in the orthonormal slab basis, with unused axes zero.
    fn data_derivatives_in_basis(
        &self,
        residual: [f64; 3],
        sigma: f64,
        nu: f64,
    ) -> ([[f64; 4]; 4], [f64; 4]) {
        let m = dot(self.u, residual);
        let mut p = [0.0; 2];
        let mut q = 0.0;
        for (i, basis) in self.observed[..self.observed_dims].iter().enumerate() {
            p[i] = dot(*basis, residual);
            q += p[i] * p[i];
        }
        let core = Core::new(m, q, self.lower, self.upper, self.observed_dims, sigma, nu);
        let k = nu * sigma * sigma;
        // Write L = F(m, V) − ν η + const, with V = Q + ν exp(2η),
        // η = ln σ. F includes the exact conditional event and marginal density.
        // Thus F_V = L_Q, F_mV = L_mQ, F_VV = L_QQ from Core;
        // V_η = 2k and V_ηη = 4k. This also includes the marginal normalization.
        let mut h = [[0.0; 4]; 4];
        h[0][0] = core.l_mm;
        h[0][3] = 2.0 * k * core.l_mq;
        h[3][0] = h[0][3];
        for i in 0..self.observed_dims {
            h[0][i + 1] = 2.0 * core.l_mq * p[i];
            h[i + 1][0] = h[0][i + 1];
            for j in 0..self.observed_dims {
                h[i + 1][j + 1] =
                    if i == j { 2.0 * core.l_q } else { 0.0 } + 4.0 * core.l_qq * (p[i] * p[j]);
            }
            h[i + 1][3] = 4.0 * k * core.l_qq * p[i];
            h[3][i + 1] = h[i + 1][3];
        }
        h[3][3] = 4.0 * k * (core.l_q + k * core.l_qq);
        let mut score = [0.0; 4];
        score[0] = core.l_m;
        score[3] = core.d_log_sigma;
        for i in 0..self.observed_dims {
            score[i + 1] = 2.0 * core.l_q * p[i];
        }
        (h, score)
    }
}

/// Restriction to free row coordinates precedes spectral clipping; restricting
/// the clipped joint Hessian instead would retain spurious mean curvature from
/// an unavailable scale direction.
fn positive_data_information(
    mut hessian: [[f64; 4]; 4],
    mut score: [f64; 4],
    free_scale: bool,
) -> Option<DataInformation> {
    if !free_scale {
        hessian[3] = [0.0; 4];
        for row in &mut hessian[..3] {
            row[3] = 0.0;
        }
        score[3] = 0.0;
    }
    let factor = positive_data_factor(hessian)?;
    score
        .iter()
        .all(|v| v.is_finite())
        .then_some(DataInformation { factor, score })
}

/// Four-dimensional Jacobi spectral positive-part square-root factor. No
/// curvature floor or absolute-value replacement of negative eigenvalues.
fn positive_data_factor(mut h: [[f64; 4]; 4]) -> Option<[[f64; 4]; 4]> {
    if !h.iter().flatten().all(|v| v.is_finite()) {
        return None;
    }
    let mut vectors = [[0.0; 4]; 4];
    for (i, row) in vectors.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    // Unlike the optimizer's 3x3 helper, use explicit symmetric updates and
    // a scaled rotation angle to avoid squaring widely disparate curvatures.
    for _ in 0..32 {
        let mut changed = false;
        for p in 0..4 {
            for q in p + 1..4 {
                let off = h[p][q];
                if off == 0.0 {
                    continue;
                }
                changed = true;
                let delta = 0.5 * h[q][q] - 0.5 * h[p][p];
                let scale = delta.abs().max(off.abs());
                let a = delta / scale;
                let b = off / scale;
                let t = if delta == 0.0 {
                    1.0
                } else {
                    b / (a + libm::copysign(libm::hypot(a, b), a))
                };
                let c = 1.0 / libm::sqrt(1.0 + t * t);
                let s = c * t;
                h[p][p] -= t * off;
                h[q][q] += t * off;
                h[p][q] = 0.0;
                h[q][p] = 0.0;
                for i in 0..4 {
                    if i != p && i != q {
                        let x = h[i][p];
                        let y = h[i][q];
                        h[i][p] = c * x - s * y;
                        h[i][q] = s * x + c * y;
                        h[p][i] = h[i][p];
                        h[q][i] = h[i][q];
                    }
                    let x = vectors[p][i];
                    let y = vectors[q][i];
                    vectors[p][i] = c * x - s * y;
                    vectors[q][i] = s * x + c * y;
                }
            }
        }
        if !changed {
            break;
        }
    }
    if !h.iter().flatten().all(|v| v.is_finite()) {
        return None;
    }
    for i in 0..4 {
        let root = libm::sqrt(h[i][i].max(0.0));
        for v in &mut vectors[i] {
            *v *= root;
        }
    }
    Some(vectors)
}

#[cfg(test)]
mod joint_data_tests {
    use super::*;

    const NU: f64 = 4.0;
    const SIGMA: f64 = 1.3;

    fn check_derivatives(hessian: [[f64; 4]; 4], score: [f64; 4], value: impl Fn([f64; 4]) -> f64) {
        let step = 2e-4;
        for i in 0..4 {
            let mut delta = [0.0; 4];
            delta[i] = step;
            let plus = value(delta);
            delta[i] = -step;
            let numeric = (plus - value(delta)) / (2.0 * step);
            assert!(
                (score[i] - numeric).abs() < 2e-6 * numeric.abs().max(1.0),
                "{i}: {} vs {numeric}",
                score[i],
            );
            for j in 0..4 {
                let at = |di: f64, dj: f64| {
                    let mut delta = [0.0; 4];
                    delta[i] += di * step;
                    delta[j] += dj * step;
                    value(delta)
                };
                let numeric = (at(1.0, 1.0) - at(1.0, -1.0) - at(-1.0, 1.0) + at(-1.0, -1.0))
                    / (4.0 * step * step);
                assert!(
                    (hessian[i][j] - numeric).abs() < 2e-6 * numeric.abs().max(1.0),
                    "{i},{j}: {} vs {numeric}",
                    hessian[i][j],
                );
            }
        }
    }

    #[test]
    fn joint_point_hessian_matches_exact_nll() {
        for r in [[0.0; 3], [0.4, -0.7, 1.2], [-3.0, 2.0, 5.0]] {
            let (hessian, _) = point_data_derivatives(r, SIGMA, NU);
            let info = point_data_information(r, SIGMA, NU, true).unwrap();
            check_derivatives(hessian, info.score, |delta| {
                let residual = core::array::from_fn(|i| r[i] + delta[i]);
                let sigma = SIGMA * libm::exp(delta[3]);
                0.5 * (NU + 3.0) * libm::log1p(dot(residual, residual) / (NU * sigma * sigma))
                    + 3.0 * libm::log(sigma)
            });
        }
        let info = point_data_information([0.0; 3], SIGMA, NU, true).unwrap();
        assert!(info.factor.iter().all(|row| row[3] == 0.0));
        assert_eq!(info.score, [0.0, 0.0, 0.0, 3.0]);
    }

    #[test]
    fn joint_slab_hessian_matches_actual_interval_and_tail_nll() {
        for (lower, upper, d) in [
            (-0.4, 0.7, 2),
            (-0.4, f64::INFINITY, 2),
            (f64::NEG_INFINITY, 0.7, 1),
            (-0.4, f64::INFINITY, 0),
        ] {
            let slab = Slab {
                u: [1.0, 0.0, 0.0],
                observed: [[0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                observed_dims: d,
                lower,
                upper,
            };
            let r = [0.3, -0.6, 0.8];
            let (hessian, _) = slab.data_derivatives_in_basis(r, SIGMA, NU);
            let info = slab.data_information(r, SIGMA, NU, true).unwrap();
            check_derivatives(hessian, info.score, |delta| {
                let residual = core::array::from_fn(|i| r[i] + delta[i]);
                slab.term(residual, SIGMA * libm::exp(delta[3]), NU).value
            });
            for axis in (d + 1)..3 {
                assert!(info.factor.iter().all(|row| row[axis] == 0.0));
                assert_eq!(info.score[axis], 0.0);
            }
        }
    }

    #[test]
    fn centered_symmetric_interval_has_no_mean_scale_cross() {
        let slab = Slab {
            u: [1.0, 0.0, 0.0],
            observed: [[0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            observed_dims: 2,
            lower: -0.4,
            upper: 0.4,
        };
        let (h, _) = slab.data_derivatives_in_basis([0.0; 3], SIGMA, NU);
        assert!(h[3][..3].iter().all(|v| v.abs() < 1e-14));
    }

    fn factor_quadratic(rows: [[f64; 4]; 4], direction: [f64; 4]) -> f64 {
        rows.iter()
            .map(|row| {
                let projection: f64 = (0..4).map(|i| row[i] * direction[i]).sum();
                projection * projection
            })
            .sum()
    }

    #[test]
    fn joint_factor_clips_negative_radial_scale_eigenvalue_not_its_absolute_value() {
        let r = [3.0, 0.0, 0.0];
        let (h, _) = point_data_derivatives(r, SIGMA, NU);
        let rows = point_data_information(r, SIGMA, NU, true).unwrap().factor;
        // The radial/log-scale 2x2 block has one positive and one negative
        // eigenvalue; the other two directions are unchanged tangential modes.
        let half_trace = 0.5 * (h[0][0] + h[3][3]);
        let radius = libm::hypot(0.5 * (h[0][0] - h[3][3]), h[0][3]);
        let positive = half_trace + radius;
        let negative = half_trace - radius;
        assert!(positive > 0.0 && negative < 0.0);
        for (lambda, expected) in [(positive, positive), (negative, 0.0)] {
            let x = h[0][3];
            let y = lambda - h[0][0];
            let norm = libm::hypot(x, y);
            let actual = factor_quadratic(rows, [x / norm, 0.0, 0.0, y / norm]);
            assert!((actual - expected).abs() < 1e-12);
        }
        assert!((factor_quadratic(rows, [0.0, 1.0, 0.0, 0.0]) - h[1][1]).abs() < 1e-12);
    }

    #[test]
    fn pinned_scale_point_agrees_with_mean_only_positive_observed() {
        for r in [[0.0; 3], [0.4, -0.7, 1.2], [3.0, 0.0, 0.0]] {
            let info = point_data_information(r, SIGMA, NU, false).unwrap();
            let k = NU * SIGMA * SIGMA;
            let alpha = (NU + 3.0) / (k + dot(r, r));
            let expected = PositiveObserved::point(r, k);
            for direction in [[1.0, 0.0, 0.0], [0.2, -0.4, 0.8]] {
                let projected = expected.transform(direction);
                let actual =
                    factor_quadratic(info.factor, [direction[0], direction[1], direction[2], 0.0]);
                assert!((actual - alpha * dot(projected, projected)).abs() < 1e-12);
            }
            assert!(info.factor.iter().all(|row| row[3] == 0.0));
            assert_eq!(info.score[3], 0.0);
        }
        let pinned = point_data_information([3.0, 0.0, 0.0], SIGMA, NU, false).unwrap();
        assert_eq!(factor_quadratic(pinned.factor, [1.0, 0.0, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn pinned_scale_tail_clips_only_observed_mean_axis() {
        let slab = Slab {
            u: [1.0, 0.0, 0.0],
            observed: [[0.0; 3]; 2],
            observed_dims: 0,
            lower: -0.4,
            upper: f64::INFINITY,
        };
        let r = [-0.4, 1.1, -2.0];
        let term = slab.term(r, SIGMA, NU);
        let pinned = slab.data_information(r, SIGMA, NU, false).unwrap();
        let free = slab.data_information(r, SIGMA, NU, true).unwrap();
        let expected = term.hessian[0][0].max(0.0);
        let actual = factor_quadratic(pinned.factor, [1.0, 0.0, 0.0, 0.0]);
        let joint = factor_quadratic(free.factor, [1.0, 0.0, 0.0, 0.0]);
        assert!((actual - expected).abs() < 1e-12);
        assert!(joint > actual + 1e-3);
        assert!(pinned.factor.iter().all(|row| row[1..] == [0.0; 3]));
        assert_eq!(pinned.score, [term.gradient[0], 0.0, 0.0, 0.0]);
    }

    #[test]
    fn dense_joint_factor_preserves_positive_eigenspace() {
        let directions = [
            [0.5, 0.5, 0.5, 0.5],
            [0.5, -0.5, 0.5, -0.5],
            [0.5, 0.5, -0.5, -0.5],
            [0.5, -0.5, -0.5, 0.5],
        ];
        let eigenvalues: [f64; 4] = [4.0, -2.0, 1.0, 0.0];
        let h = core::array::from_fn(|i| {
            core::array::from_fn(|j| {
                (0..4)
                    .map(|k| eigenvalues[k] * directions[k][i] * directions[k][j])
                    .sum()
            })
        });
        let rows = positive_data_factor(h).unwrap();
        for i in 0..4 {
            let expected = eigenvalues[i].max(0.0);
            assert!((factor_quadratic(rows, directions[i]) - expected).abs() < 1e-12);
            for j in 0..i {
                let sum = core::array::from_fn(|k| directions[i][k] + directions[j][k]);
                let expected = expected + eigenvalues[j].max(0.0);
                assert!((factor_quadratic(rows, sum) - expected).abs() < 1e-12);
            }
        }
    }
}

/// Transforms optimizer-whitened derivatives into the Gram factor of the positive observed Hessian.
/// Point rows retain their external Student-t weight.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PositiveObserved(Mat3);

impl PositiveObserved {
    pub(crate) const IDENTITY: Self = Self(Mat3::IDENTITY);

    pub(crate) fn point(residual: [f64; 3], nu_variance: f64) -> Self {
        let squared = dot(residual, residual);
        let q = nu_variance + squared;
        let radial = 1.0 - 2.0 * squared / q;
        let shift = if radial > 0.0 {
            -2.0 / (q * (1.0 + libm::sqrt(radial)))
        } else {
            -1.0 / squared
        };
        Self(Mat3(core::array::from_fn(|i| {
            core::array::from_fn(|j| {
                (if i == j { 1.0 } else { 0.0 }) + shift * residual[i] * residual[j]
            })
        })))
    }

    pub(crate) fn transform(self, derivative: [f64; 3]) -> [f64; 3] {
        self.0.mul_vec(derivative)
    }

    pub(crate) fn action(self, derivative: [f64; 3]) -> [f64; 3] {
        self.0.transpose().mul_vec(self.transform(derivative))
    }
}

/// A slab term recast in the row machinery's `α I + c·r rᵀ` form.
///
/// With a positive model `H⁺ = L Lᵀ` on the term's basis `B`, the row's residual becomes
/// `ρ = L⁻¹ Bᵀ g` and its output map `W = Lᵀ Bᵀ`. Then `Jᵀ Wᵀ ρ = Jᵀ g`, `Jᵀ Wᵀ W J = Jᵀ H⁺ J`
/// and a prediction-curvature contraction with `ρ` after mixing by `W` is one with `g`.
/// The exact Hessian is `H⁺ + c·g gᵀ`; `c` is `None` when no rank-one change along `g` makes
/// the exact Hessian positive, and the row then carries the positive model only.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Whitened {
    pub map: [[f64; 3]; 3],
    pub residual: [f64; 3],
    pub robust: Option<f64>,
}

impl Whitened {
    /// `H⁺ = H + γ g gᵀ` on the basis, with `γ ≥ 0` the larger of the Fisher floor
    /// `ĝᵀH⁺ĝ ≥ |g|²` and twice the least positive-semidefinite shift. Without a valid shift
    /// `H⁺` is `H` with absolute eigenvalues.
    pub(crate) fn new(
        slab: &Slab,
        term: &SlabTerm,
        observed: Option<&mut PositiveObserved>,
    ) -> Option<Self> {
        let (basis, n) = slab.basis();
        let mut g = [0.0_f64; 3];
        let mut h = [[0.0_f64; 3]; 3];
        for i in 0..n {
            g[i] = dot(basis[i], term.gradient);
            for j in 0..n {
                h[i][j] = dot(basis[i], mat_vec(&term.hessian, basis[j]));
            }
        }
        let norm2: f64 = g.iter().map(|value| value * value).sum();
        if !(norm2 > 0.0 && norm2.is_finite()) {
            return None;
        }
        let (values, vectors) = symmetric_eigen(h, n);
        let negatives = values[..n].iter().filter(|value| **value < 0.0).count();
        let along = quadratic(&h, g, n) / norm2;
        let fisher = ((norm2 - along) / norm2).max(0.0);
        let mut positive = h;
        let mut robust = None;
        let shift = match negatives {
            0 => Some(0.0),
            1 => {
                // `det(H + γ g gᵀ) = det(H)(1 + γ gᵀH⁻¹g)`.
                let mut inverse_form = 0.0;
                for k in 0..n {
                    let projection = dot_n(vectors[k], g, n);
                    inverse_form += projection * projection / values[k];
                }
                (inverse_form < 0.0).then(|| -1.0 / inverse_form)
            }
            _ => None,
        };
        match shift {
            Some(least) => {
                let gamma = fisher.max(2.0 * least);
                for i in 0..n {
                    for j in 0..n {
                        positive[i][j] += gamma * g[i] * g[j];
                    }
                }
                robust = Some(-gamma);
            }
            None => {
                let largest = values[..n].iter().fold(0.0_f64, |acc, v| acc.max(v.abs()));
                positive = [[0.0; 3]; 3];
                for k in 0..n {
                    let value = values[k].abs().max(1e-12 * largest);
                    for i in 0..n {
                        for j in 0..n {
                            positive[i][j] += value * vectors[k][i] * vectors[k][j];
                        }
                    }
                }
            }
        }
        let lower = cholesky(positive, n)?;
        if let Some(observed) = observed {
            // T Lᵀ = sqrt(Λ₊) Vᵀ on the observed basis.
            let mut transform = [[0.0; 3]; 3];
            for (k, row) in transform.iter_mut().enumerate().take(n) {
                let scale = libm::sqrt(values[k].max(0.0));
                let rhs = vectors[k].map(|value| scale * value);
                *row = forward_substitute(&lower, rhs, n);
            }
            *observed = PositiveObserved(Mat3(transform));
        }
        let reduced = forward_substitute(&lower, g, n);
        let mut map = [[0.0_f64; 3]; 3];
        for row in 0..n {
            for axis in 0..3 {
                let mut value = 0.0;
                for k in row..n {
                    value += lower[k][row] * basis[k][axis];
                }
                map[row][axis] = value;
            }
        }
        let residual = [reduced[0], reduced[1], reduced[2]];
        if !map
            .iter()
            .flatten()
            .chain(&residual)
            .all(|value| value.is_finite())
        {
            return None;
        }
        Some(Self {
            map,
            residual,
            robust,
        })
    }
}

/// A slab row prepared for the row machinery.
pub(crate) struct SlabRow {
    /// Term value, including its `ln σ` normalization.
    pub value: f64,
    /// Coefficient of `(Jᵀρ)(Jᵀρ)ᵀ` before the sample weight; zero when the row carries only
    /// the positive model.
    pub robust: f64,
    pub sigma: SlabSigma,
}

/// Rewrites `out` and `jac` so the row machinery sees the slab term (see [`Whitened`]).
pub(crate) fn apply(
    slab: &Slab,
    weight: f64,
    sigma: f64,
    nu: f64,
    out: &mut EvalOutput,
    jac: &mut Jac,
    observed: Option<&mut PositiveObserved>,
) -> Option<SlabRow> {
    let residual = out.residual;
    let term = slab.term(residual, sigma, nu);
    if !(term.value.is_finite()
        && term.gradient.iter().all(|value| value.is_finite())
        && term.hessian.iter().flatten().all(|value| value.is_finite()))
    {
        return None;
    }
    let whitened = Whitened::new(slab, &term, observed)?;
    let map = Mat3(whitened.map);
    out.residual = whitened.residual;
    for derivative in jac.derivs.iter_mut() {
        *derivative = map.mul_vec(*derivative);
    }
    out.clip_jacobian = map.mul(&out.clip_jacobian);
    if let Some(second) = out.second.as_mut() {
        for index in 0..81 {
            let mixed = map.mul_vec([
                second.prediction[0][index],
                second.prediction[1][index],
                second.prediction[2][index],
            ]);
            for channel in 0..3 {
                second.prediction[channel][index] = mixed[channel];
            }
        }
        for slot in second.gradient.iter_mut() {
            *slot = map.mul_vec(*slot);
        }
    }
    if let Some(curvature) = out.curvature.as_mut() {
        curvature.mix(&whitened.map);
    }
    Some(SlabRow {
        value: term.value,
        robust: whitened.robust.unwrap_or(0.0),
        sigma: slab.sigma_sample(weight, residual),
    })
}

/// Value-only form of [`apply`] for rows without a Jacobian.
pub(crate) fn value(
    slab: &Slab,
    weight: f64,
    residual: [f64; 3],
    sigma: f64,
    nu: f64,
) -> Option<SlabValue> {
    let term = slab.term(residual, sigma, nu);
    if !term.value.is_finite() {
        return None;
    }
    let whitened = Whitened::new(slab, &term, None)?;
    Some(SlabValue {
        value: term.value,
        residual: whitened.residual,
        sigma: slab.sigma_sample(weight, residual),
    })
}

pub(crate) struct SlabValue {
    pub value: f64,
    /// The row residual `ρ` of [`Whitened`].
    pub residual: [f64; 3],
    pub sigma: SlabSigma,
}

fn ucs_array(xyz: Xyz) -> [f64; 3] {
    let ucs = ucs_of_xyz(xyz);
    [ucs.j, ucs.a, ucs.b]
}

/// UCS image of a unit step in linear output channel `channel`.
fn channel_direction(jacobian: &[[f64; 3]; 3], to_xyz: &Mat3, channel: usize) -> [f64; 3] {
    let xyz = [
        to_xyz.0[0][channel],
        to_xyz.0[1][channel],
        to_xyz.0[2][channel],
    ];
    Mat3(*jacobian).mul_vec(xyz)
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// `u·v` over the axes `u` involves.
///
/// At an achromatic point `u` is the J′ axis and the a′b′ rows of the UCS Jacobian are
/// non-finite or meaningless.
fn along(u: [f64; 3], v: [f64; 3]) -> f64 {
    (0..3)
        .filter(|&axis| u[axis] != 0.0)
        .map(|axis| u[axis] * v[axis])
        .sum()
}

fn dot_n(a: [f64; 3], b: [f64; 3], n: usize) -> f64 {
    (0..n).map(|i| a[i] * b[i]).sum()
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit(v: [f64; 3]) -> Option<[f64; 3]> {
    let norm = dot(v, v).sqrt();
    (norm > 0.0 && norm.is_finite()).then(|| v.map(|value| value / norm))
}

fn mat_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

fn quadratic(m: &[[f64; 3]; 3], v: [f64; 3], n: usize) -> f64 {
    let mut total = 0.0;
    for i in 0..n {
        for j in 0..n {
            total += v[i] * m[i][j] * v[j];
        }
    }
    total
}

/// Orthonormal pair completing `u`, seeded by the axis least aligned with it.
fn complement(u: [f64; 3]) -> [[f64; 3]; 2] {
    let mut axis = 0;
    for candidate in 1..3 {
        if u[candidate].abs() < u[axis].abs() {
            axis = candidate;
        }
    }
    let mut seed = [0.0_f64; 3];
    seed[axis] = 1.0;
    let along = dot(seed, u);
    let first = unit(sub(seed, u.map(|value| value * along))).unwrap_or([0.0; 3]);
    [first, cross(u, first)]
}

/// Cyclic Jacobi eigen-decomposition of the leading `n × n` block; eigenvectors are rows.
fn symmetric_eigen(mut a: [[f64; 3]; 3], n: usize) -> ([f64; 3], [[f64; 3]; 3]) {
    let mut v = [[0.0_f64; 3]; 3];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..32 {
        let mut off = 0.0;
        for p in 0..n {
            for q in p + 1..n {
                off += a[p][q] * a[p][q];
            }
        }
        if off == 0.0 {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                if a[p][q] == 0.0 {
                    continue;
                }
                let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for k in 0..n {
                    let akp = a[k][p];
                    let akq = a[k][q];
                    a[k][p] = c * akp - s * akq;
                    a[k][q] = s * akp + c * akq;
                }
                for k in 0..n {
                    let apk = a[p][k];
                    let aqk = a[q][k];
                    a[p][k] = c * apk - s * aqk;
                    a[q][k] = s * apk + c * aqk;
                }
                for k in 0..n {
                    let vkp = v[k][p];
                    let vkq = v[k][q];
                    v[k][p] = c * vkp - s * vkq;
                    v[k][q] = s * vkp + c * vkq;
                }
            }
        }
    }
    let mut vectors = [[0.0_f64; 3]; 3];
    for k in 0..n {
        for i in 0..n {
            vectors[k][i] = v[i][k];
        }
    }
    ([a[0][0], a[1][1], a[2][2]], vectors)
}

/// Lower Cholesky factor of the leading `n × n` block, `None` unless positive definite.
fn cholesky(a: [[f64; 3]; 3], n: usize) -> Option<[[f64; 3]; 3]> {
    let mut l = [[0.0_f64; 3]; 3];
    for i in 0..n {
        for j in 0..=i {
            let mut sum = a[i][j];
            for k in 0..j {
                sum -= l[i][k] * l[j][k];
            }
            if i == j {
                if sum.is_nan() || sum <= 0.0 {
                    return None;
                }
                l[i][i] = sum.sqrt();
            } else {
                l[i][j] = sum / l[j][j];
            }
        }
    }
    Some(l)
}

fn forward_substitute(l: &[[f64; 3]; 3], b: [f64; 3], n: usize) -> [f64; 3] {
    let mut x = [0.0_f64; 3];
    for i in 0..n {
        let mut sum = b[i];
        for k in 0..i {
            sum -= l[i][k] * x[k];
        }
        x[i] = sum / l[i][i];
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    const NU: f64 = 4.0;
    const SIGMA: f64 = 1.3;

    fn slab(out: [f32; 3]) -> Slab {
        match Observation::of(out, RgbSpace::Srgb, 1.06) {
            Observation::Slab(slab) => *slab,
            Observation::Point => panic!("{out:?} is a point observation"),
        }
    }

    fn slabs() -> Vec<(&'static str, Slab)> {
        vec![
            ("one floor", slab([0.0, 0.2, 0.3])),
            ("two floors", slab([0.0, 0.0, 0.3])),
            ("black", slab([0.0, 0.0, 0.0])),
            ("ceiling", slab([1.0, 0.5, 0.2])),
            ("red", slab([1.0, 0.0, 0.0])),
            ("white", slab([1.0, 1.0, 1.0])),
            ("toe interval", slab([0.0008, 0.0012, 0.0010])),
            ("neutral toe interval", slab([0.0010, 0.0010, 0.0010])),
        ]
    }

    const RESIDUALS: [[f64; 3]; 4] = [
        [0.4, -0.3, 0.2],
        [-3.0, 1.5, -0.7],
        [6.0, 0.1, 2.0],
        [-0.05, 0.02, 0.01],
    ];

    fn relative(a: f64, b: f64, scale: f64) -> f64 {
        (a - b).abs() / (a.abs().max(b.abs()).max(scale))
    }

    #[test]
    fn bounds_are_read_from_exact_stored_values() {
        for space in [RgbSpace::Srgb, RgbSpace::AdobeRgb] {
            assert_eq!(
                channel_bounds([0.0, 1.0, 0.5], space),
                [Some(ChannelBound::Floor), Some(ChannelBound::Ceiling), None]
            );
            let one_code_up = space.decode(1.0 / 255.0) as f32;
            let one_code_down = space.decode(254.0 / 255.0) as f32;
            assert_eq!(
                channel_bounds([one_code_up, one_code_down, 0.5], space),
                [None, None, None]
            );
        }
        assert!(Observation::of([0.0, 0.2, 0.3], RgbSpace::Srgb, 1.06).censored());
        assert!(!Observation::of([0.0008, 0.3, 0.2], RgbSpace::Srgb, 1.06).censored());
    }

    #[test]
    fn slab_gradient_and_hessian_match_differences() {
        let h = 1e-5;
        for (name, slab) in slabs() {
            for residual in RESIDUALS {
                let term = slab.term(residual, SIGMA, NU);
                for axis in 0..3 {
                    let mut plus = residual;
                    let mut minus = residual;
                    plus[axis] += h;
                    minus[axis] -= h;
                    let up = slab.term(plus, SIGMA, NU);
                    let down = slab.term(minus, SIGMA, NU);
                    let numeric = (up.value - down.value) / (2.0 * h);
                    assert!(
                        relative(term.gradient[axis], numeric, 1e-3) < 1e-6,
                        "{name} {residual:?} gradient {axis}: {} vs {numeric}",
                        term.gradient[axis]
                    );
                    for other in 0..3 {
                        let numeric = (up.gradient[other] - down.gradient[other]) / (2.0 * h);
                        assert!(
                            relative(term.hessian[axis][other], numeric, 1e-3) < 1e-5,
                            "{name} {residual:?} hessian {axis},{other}: {} vs {numeric}",
                            term.hessian[axis][other]
                        );
                    }
                }
                let log_sigma = libm::log(SIGMA);
                let sample = SigmaSample::Slab(slab.sigma_sample(1.0, residual));
                let numeric = (slab.term(residual, libm::exp(log_sigma + h), NU).value
                    - slab.term(residual, libm::exp(log_sigma - h), NU).value)
                    / (2.0 * h);
                assert!(
                    relative(sample.d_log_sigma(log_sigma, NU), numeric, 1e-3) < 1e-6,
                    "{name} {residual:?} d/dlogσ"
                );
            }
        }
    }

    #[test]
    fn a_narrow_interval_is_the_point_likelihood() {
        let u = unit([0.6, 0.3, -0.2]).unwrap();
        let slab = Slab {
            u,
            observed: complement(u),
            observed_dims: 2,
            lower: -1e-4,
            upper: 1e-4,
        };
        for residual in RESIDUALS {
            let squared: f64 = residual.iter().map(|value| value * value).sum();
            let point = 0.5 * (NU + 3.0) * libm::log1p(squared / (NU * SIGMA * SIGMA))
                + 3.0 * libm::log(SIGMA);
            let term = slab.term(residual, SIGMA, NU);
            assert!(
                (term.value - point).abs() < 1e-8,
                "{} vs {point}",
                term.value
            );
            let alpha = (NU + 3.0) / (NU * SIGMA * SIGMA + squared);
            for axis in 0..3 {
                assert!((term.gradient[axis] - alpha * residual[axis]).abs() < 1e-7);
            }
        }
    }

    #[test]
    fn a_censored_channel_stops_pulling_once_the_prediction_is_past_its_bound() {
        let slab = slab([0.0, 0.2, 0.3]);
        let u = slab.direction();
        let at = |distance: f64| slab.term(u.map(|value| distance * value), SIGMA, NU);
        let beyond = at(10.0 * SIGMA);
        let further = at(20.0 * SIGMA);
        let short = at(-2.0 * SIGMA);
        assert!((beyond.value - further.value).abs() < 1e-3);
        assert!(short.value - beyond.value > 2.0);
        assert!(dot(short.gradient, u) < 0.0);
        assert!(dot(beyond.gradient, u).abs() < 1e-3 * dot(short.gradient, u).abs());
    }

    #[test]
    fn the_bound_event_is_at_the_reference_clip() {
        for bounds in [[0.0_f32; 3], [1.0_f32; 3]] {
            let slab = slab(bounds);
            let space = RgbSpace::Srgb;
            let target = ucs_array(space.rgb_linear_to_xyz(Rgb::from_array(bounds.map(f64::from))));
            let point = bounds
                .map(|value| looklab_model::clip::soft_clip(f64::from(value), REFERENCE_CLIP));
            let predicted = ucs_array(space.rgb_linear_to_xyz(Rgb::from_array(point)));
            let residual = sub(predicted, target);
            let cost = slab.term(residual, SIGMA, NU).value;
            assert!((cost - libm::log(2.0)).abs() < 1e-12, "{bounds:?}: {cost}");
        }
    }

    #[test]
    fn point_observed_curvature_only_clips_the_radial_eigenvalue() {
        for (residual, expected) in [
            ([0.0; 3], 1.0),
            ([1.0, 0.0, 0.0], 0.6),
            ([3.0, 0.0, 0.0], 0.0),
        ] {
            let observed = PositiveObserved::point(residual, 4.0);
            let action = observed.action([1.0, 2.0, 3.0]);
            assert!((action[0] - expected).abs() < 1e-12);
            assert_eq!(&action[1..], &[2.0, 3.0]);
        }
    }

    #[test]
    fn slab_observed_curvature_preserves_positive_eigenvalues() {
        for (name, slab) in slabs() {
            for residual in RESIDUALS {
                let term = slab.term(residual, SIGMA, NU);
                let mut observed = PositiveObserved::IDENTITY;
                let whitened = Whitened::new(&slab, &term, Some(&mut observed)).expect("whitened");
                let (basis, n) = slab.basis();
                let h = core::array::from_fn(|i| {
                    core::array::from_fn(|j| dot(basis[i], mat_vec(&term.hessian, basis[j])))
                });
                let (values, vectors) = symmetric_eigen(h, n);
                for k in 0..n {
                    let raw = core::array::from_fn(|axis| {
                        (0..n).map(|i| vectors[k][i] * basis[i][axis]).sum()
                    });
                    let projected = observed.transform(Mat3(whitened.map).mul_vec(raw));
                    let actual = dot(projected, projected);
                    let expected = values[k].max(0.0);
                    assert!(
                        (actual - expected).abs() <= 1e-8 * expected.max(1.0),
                        "{name} {residual:?}: {actual} != {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn whitened_rows_reproduce_the_gradient_and_hessian() {
        for (name, slab) in slabs() {
            for residual in RESIDUALS {
                let term = slab.term(residual, SIGMA, NU);
                let whitened = Whitened::new(&slab, &term, None).expect("whitened");
                let map = whitened.map;
                let rho = whitened.residual;
                let mut gradient = [0.0_f64; 3];
                let mut positive = [[0.0_f64; 3]; 3];
                for i in 0..3 {
                    for row in 0..3 {
                        gradient[i] += map[row][i] * rho[row];
                        for j in 0..3 {
                            positive[i][j] += map[row][i] * map[row][j];
                        }
                    }
                }
                for i in 0..3 {
                    assert!(
                        relative(gradient[i], term.gradient[i], 1e-6) < 1e-10,
                        "{name}"
                    );
                }
                if let Some(robust) = whitened.robust {
                    for i in 0..3 {
                        for j in 0..3 {
                            let exact =
                                positive[i][j] + robust * term.gradient[i] * term.gradient[j];
                            assert!(
                                relative(exact, term.hessian[i][j], 1e-6) < 1e-9,
                                "{name} {residual:?} ({i},{j})"
                            );
                        }
                    }
                }
                let (values, _) = symmetric_eigen(positive, 3);
                assert!(values.iter().all(|value| *value >= -1e-12), "{name}");
            }
        }
    }
}
