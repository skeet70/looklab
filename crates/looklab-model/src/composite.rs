// SPDX-License-Identifier: AGPL-3.0-or-later
//! Strict UCS inverse → linear-RGB soft clip → UCS composite and its first
//! derivative.
//!
//! The composite is `F ∘ C ∘ P`: `P` is the CAM16-UCS inverse of the pre-clip
//! appearance, `C` the per-channel soft clip in the output space's linear RGB
//! (docs/02 §3.4) and `F` the reference CAM16-UCS forward model. The stages do
//! not compose as a Jacobian product at a pre-clip neutral: `P`'s chromatic
//! derivative is zero there (the response departure is `O(|z|^(10/9))`), `F`'s
//! is unbounded (its chroma scales as `|z|^(9/10)`), and `F ∘ P` is the
//! identity.
//!
//! At a pre-clip neutral whose clipped output is also the reference neutral,
//! with clip slope `a = c'(Y)`, pre-clip neutral luminance `Y` and post-clip
//! neutral luminance `Yc`:
//!
//! ```text
//! ∂J'/∂J'₀ = a·g'(Yc)/g'(Y)
//! ∂a'/∂a'₀ = ∂b'/∂b'₀ = a^(9/10)·(s_c/s)^(9/10)·(J_c/J)^(1/2)·(D/D_c)^(9/10)
//! ```
//!
//! `g` is the neutral `J'(Y)` curve, `s = dR'a/dR'c` the response-compression
//! slope, `J` the CAM16 lightness and `D = temporary_denominator(R'a)` at each
//! neutral; the cross terms vanish. Both slopes are `1` with the clip inactive.
//!
//! The chromatic map is `λ·z + (c2/2)·λ·(1-λ)·|z|z + O(|z|^(19/9))`: gradient continuous and
//! locally Lipschitz, classical Hessian undefined at the crossing, fit curvature Gauss-Newton.
//!
//! A chromatic input whose clipped output is near the neutral axis is evaluated in
//! departure coordinates; only an appearance exactly on the axis is singular.

use looklab_color::ucs::Ucs;
use looklab_color::{Mat3, Rgb, RgbSpace, WhiteRelativeXyz, Xyz};

use crate::clip::{
    preclip_xyz_jacobian, soft_clip, soft_clip_departure, soft_clip_derivative,
    soft_clip_k_derivative,
};
use crate::domain_penalty::{DomainViolation, check_published_inverse};
use crate::look::{ucs_xyz_jacobian, ucs_xyz_jacobian_departure};
use crate::solve;

/// `∂(post-clip J'a'b')/∂(pre-clip J'a'b')`.
pub type CompositeJacobian = [[f64; 3]; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositeRegularity {
    /// Both points are chromatic; the stage Jacobians compose.
    Smooth,
    /// Pre-clip and post-clip are both the reference neutral.
    NeutralCrossing {
        clip_active: bool,
        /// Clip slope at the neutral channel; `1` with the clip inactive.
        clip_slope: f64,
        /// Chromatic slope; `1` with the clip inactive.
        chroma_slope: f64,
    },
    /// Pre-clip neutral whose clipped output is chromatic: the inverse's zero
    /// chromatic derivative multiplies a smooth forward map.
    NeutralInverse,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositeSingularity {
    /// A chromatic pre-clip point whose post-clip appearance is exactly on the neutral
    /// axis, where the forward UCS chroma scales as `|z|^(9/10)`.
    ForwardNeutral,
    /// A derivative row that is not finite, so the composed response is undefined.
    NonFinite,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositeDerivative {
    Finite {
        jacobian: CompositeJacobian,
        /// `∂(post-clip J'a'b')/∂k`.
        jacobian_k: [f64; 3],
        regularity: CompositeRegularity,
    },
    Singular(CompositeSingularity),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositeChart {
    /// Absolute XYZ with the ordinary forward functions.
    Absolute,
    /// White-relative departure with the departure forward functions.
    WhiteRelative,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositePoint {
    /// Post-clip appearance.
    pub value: Ucs,
    pub xyz_post: Xyz,
    /// White-relative departure; used when `chart` is `WhiteRelative`.
    pub xyz_departure: WhiteRelativeXyz,
    /// Coordinate chart that produced `value` and the finite derivative.
    pub chart: CompositeChart,
    /// `d(pre-clip XYZ)/d(pre-clip J'a'b')`.
    pub preclip_jacobian: [[f64; 3]; 3],
    /// Raw forward `d(J'a'b')/dXYZ` from the selected chart; NaN at an exact neutral
    /// post, where `derivative` remains the finite composite derivative.
    pub forward_jacobian: [[f64; 3]; 3],
    /// Pre-clip linear RGB channels.
    pub channels: [f64; 3],
    /// Per-channel `c'(x)`.
    pub clip_slope: [f64; 3],
    pub derivative: CompositeDerivative,
    /// Smallest strict inverse feasibility margin.
    pub minimum_margin: f64,
}

/// # Errors
///
/// [`DomainViolation`] when the pre-clip inverse is not strictly feasible.
pub fn evaluate(
    pre: Ucs,
    output_space: RgbSpace,
    k: f64,
) -> Result<CompositePoint, DomainViolation> {
    let strict = check_published_inverse(pre)?;
    let (xyz_pre, preclip) = preclip_xyz_jacobian(pre);
    let channels = xyz_channels(output_space, xyz_pre);
    let clipped = channels.map(|value| soft_clip(value, k));
    let xyz_post = output_space.rgb_linear_to_xyz(Rgb::new(clipped[0], clipped[1], clipped[2]));
    let clip_slope = channels.map(|value| soft_clip_derivative(value, k));
    let clip = output_space
        .to_xyz_matrix()
        .mul(&Mat3::diag(clip_slope))
        .mul(&output_space.from_xyz_matrix());
    let clip_k_slope = channels.map(|value| soft_clip_k_derivative(value, k));
    let clip_k = output_space.to_xyz_matrix().mul_vec(clip_k_slope);

    let white = solve::reference_white();
    let xyz_departure = if output_space.white() == white {
        WhiteRelativeXyz::from_array(
            output_space
                .to_xyz_matrix()
                .mul_vec(channels.map(|value| soft_clip_departure(value, k))),
        )
    } else {
        WhiteRelativeXyz::between(xyz_post, white)
    };

    // White-relative coordinates retain sub-ULP clipped departures.
    let norm_inf = |value: [f64; 3]| {
        value
            .iter()
            .fold(0.0_f64, |largest, entry| largest.max(entry.abs()))
    };
    let (chart, value, mut rows) =
        if norm_inf(xyz_departure.to_array()) <= norm_inf(xyz_post.to_array()) {
            let (value, rows) = chart_at_departure(xyz_departure);
            (CompositeChart::WhiteRelative, value, rows)
        } else {
            let (value, rows) = ucs_xyz_jacobian(xyz_post);
            (CompositeChart::Absolute, value, rows)
        };
    let departure_norm = norm_inf(xyz_departure.to_array());
    let shoulder_chain = departure_norm < f64::MIN_POSITIVE
        && channels.iter().all(|value| *value > 1.0 - k)
        && clip_slope.iter().any(|value| *value != 0.0);

    // The inverse resolves no chroma when its reconstructed responses are equal, so such
    // an input is the neutral at the composition's resolution.
    let neutral_at_resolution = output_space.white() == white
        && strict.responses[0] == strict.responses[1]
        && strict.responses[1] == strict.responses[2];
    // A chromatic input deep in the upper clip shoulder clips to the neutral output
    // channel. The post-clip XYZ equals the reference white only to matrix roundoff, so
    // the predicate is on the clipped output channels, which are exactly the neutral.
    let upper_shoulder_neutral = output_space.white() == white
        && channels.iter().all(|value| *value > 1.0 - k)
        && clipped.iter().all(|value| *value == 1.0);
    let derivative = if (pre.a == 0.0 && pre.b == 0.0) || neutral_at_resolution {
        checked(neutral_derivative(
            &Stages {
                xyz_pre,
                xyz_post,
                channels,
                preclip: Mat3(preclip),
                clip,
                clip_k,
            },
            output_space,
            k,
        ))
    } else if shoulder_chain {
        // The stored XYZ departure is subnormal, so its RGB direction may have been
        // lost before scaling. Build the chain from normalized clip slopes instead.
        let (jacobian, jacobian_k, actual_rows) =
            shoulder_chain_from_slopes(output_space, clip_slope, clip_k_slope, k, preclip);
        rows = actual_rows;
        let regularity = if upper_shoulder_neutral {
            let neutral_slope = soft_clip_derivative(xyz_pre.y, k);
            let chroma = chroma_slope(xyz_pre, xyz_post, neutral_slope);
            CompositeRegularity::NeutralCrossing {
                clip_active: true,
                clip_slope: neutral_slope,
                chroma_slope: chroma,
            }
        } else {
            CompositeRegularity::Smooth
        };
        finite_derivative(jacobian, jacobian_k, regularity)
    } else if upper_shoulder_neutral {
        // Deep in the shoulder the post-clip output is the neutral and the post maps
        // are undefined; keep the ordinary first-order chain through the soft clip.
        let neutral_slope = soft_clip_derivative(xyz_pre.y, k);
        let chroma = chroma_slope(xyz_pre, xyz_post, neutral_slope);
        let regularity = CompositeRegularity::NeutralCrossing {
            clip_active: true,
            clip_slope: neutral_slope,
            chroma_slope: chroma,
        };
        // The shoulder slope is about `2|d|/k` while the white-relative chart
        // Jacobian grows only as `|d|^(-1/10)`, so the chain is `O(|d|^(9/10))`.
        // The chart evaluates a small nonzero opponent norm and its angular
        // derivative with scaled arithmetic, so a representable departure keeps
        // the ordinary first-order product. Only an exactly zero departure with
        // every clip slope zero has the exact zero chain.
        let zero_departure = xyz_departure.to_array().iter().all(|value| *value == 0.0);
        if zero_departure && clip_slope.iter().all(|value| *value == 0.0) {
            CompositeDerivative::Finite {
                jacobian: [[0.0; 3]; 3],
                jacobian_k: [0.0; 3],
                regularity,
            }
        } else {
            finite_derivative(
                Mat3(rows).mul(&clip).mul(&Mat3(preclip)).0,
                Mat3(rows).mul_vec(clip_k),
                regularity,
            )
        }
    } else if value.a == 0.0 && value.b == 0.0 {
        CompositeDerivative::Singular(CompositeSingularity::ForwardNeutral)
    } else {
        finite_derivative(
            Mat3(rows).mul(&clip).mul(&Mat3(preclip)).0,
            Mat3(rows).mul_vec(clip_k),
            CompositeRegularity::Smooth,
        )
    };
    Ok(CompositePoint {
        value,
        xyz_post,
        xyz_departure,
        chart,
        preclip_jacobian: preclip,
        forward_jacobian: rows,
        channels,
        clip_slope,
        derivative,
        minimum_margin: strict.minimum_margin,
    })
}

struct Stages {
    xyz_pre: Xyz,
    xyz_post: Xyz,
    channels: [f64; 3],
    preclip: Mat3,
    clip: Mat3,
    clip_k: [f64; 3],
}

fn checked(derivative: CompositeDerivative) -> CompositeDerivative {
    match derivative {
        CompositeDerivative::Finite {
            jacobian,
            jacobian_k,
            regularity,
        } => finite_derivative(jacobian, jacobian_k, regularity),
        other => other,
    }
}

fn finite_derivative(
    jacobian: CompositeJacobian,
    jacobian_k: [f64; 3],
    regularity: CompositeRegularity,
) -> CompositeDerivative {
    if jacobian.iter().flatten().all(|value| value.is_finite())
        && jacobian_k.iter().all(|value| value.is_finite())
    {
        CompositeDerivative::Finite {
            jacobian,
            jacobian_k,
            regularity,
        }
    } else {
        CompositeDerivative::Singular(CompositeSingularity::NonFinite)
    }
}

fn neutral_derivative(stages: &Stages, output_space: RgbSpace, k: f64) -> CompositeDerivative {
    let Stages {
        xyz_pre,
        xyz_post,
        channels,
        preclip,
        clip,
        clip_k,
    } = stages;
    let active = channels.iter().any(|value| !(k..=1.0 - k).contains(value));
    if !active {
        return CompositeDerivative::Finite {
            jacobian: Mat3::IDENTITY.0,
            jacobian_k: [0.0; 3],
            regularity: CompositeRegularity::NeutralCrossing {
                clip_active: false,
                clip_slope: 1.0,
                chroma_slope: 1.0,
            },
        };
    }
    if output_space.white() != solve::reference_white() {
        let rows = Mat3(ucs_xyz_jacobian(*xyz_post).1);
        return CompositeDerivative::Finite {
            jacobian: rows.mul(clip).mul(preclip).0,
            jacobian_k: rows.mul_vec(*clip_k),
            regularity: CompositeRegularity::NeutralInverse,
        };
    }
    let slope = soft_clip_derivative(xyz_pre.y, k);
    let chroma = chroma_slope(*xyz_pre, *xyz_post, slope);
    let lightness = lightness_slope(xyz_pre.y, xyz_post.y, slope);
    CompositeDerivative::Finite {
        jacobian: [
            [lightness, 0.0, 0.0],
            [0.0, chroma, 0.0],
            [0.0, 0.0, chroma],
        ],
        jacobian_k: [
            neutral_curve_slope(xyz_post.y) * soft_clip_k_derivative(xyz_pre.y, k),
            0.0,
            0.0,
        ],
        regularity: CompositeRegularity::NeutralCrossing {
            clip_active: true,
            clip_slope: slope,
            chroma_slope: chroma,
        },
    }
}

/// `a^(9/10)·(s_c/s)^(9/10)·(J_c/J)^(1/2)·(D/D_c)^(9/10)`.
fn chroma_slope(xyz_pre: Xyz, xyz_post: Xyz, clip_slope: f64) -> f64 {
    let before = neutral_state(xyz_pre);
    let after = neutral_state(xyz_post);
    libm::pow(clip_slope, 0.9)
        * libm::pow(after.response_slope / before.response_slope, 0.9)
        * (after.lightness / before.lightness).sqrt()
        * libm::pow(before.denominator / after.denominator, 0.9)
}

/// `a·g'(Yc)/g'(Y)` with `g` the neutral `J'(Y)` curve.
fn lightness_slope(y_before: f64, y_after: f64, clip_slope: f64) -> f64 {
    clip_slope * neutral_curve_slope(y_after) / neutral_curve_slope(y_before)
}

fn neutral_curve_slope(y: f64) -> f64 {
    crate::deriv::reference_cam16().neutral_j_and_dj_dy(y).1
}

struct NeutralState {
    response_slope: f64,
    lightness: f64,
    denominator: f64,
}

fn neutral_state(xyz: Xyz) -> NeutralState {
    let opponent = solve::reference_model().cone_opponent(xyz);
    NeutralState {
        response_slope: response_slope(opponent.rgb_c[0], opponent.rgb_a[0]),
        lightness: opponent.lightness,
        denominator: opponent.denominator,
    }
}

/// `dR'a/dR'c` of the response compression, recovered from the value pair.
///
/// With `f = (F_L·R'c/100)^0.42` and `R'a = 400·f/(27.13 + f) + 0.1`, the
/// inverse `f = 27.13·(R'a − 0.1)/(400.1 − R'a)` gives
/// `dR'a/dR'c = 0.42·(R'a − 0.1)·(400.1 − R'a)/(400·R'c)`.
fn response_slope(rgb_c: f64, rgb_a: f64) -> f64 {
    0.42 * (rgb_a - 0.1) * (400.1 - rgb_a) / (400.0 * rgb_c)
}

fn xyz_channels(space: RgbSpace, xyz: Xyz) -> [f64; 3] {
    let rgb = space.xyz_to_rgb_linear(xyz);
    [rgb.r, rgb.g, rgb.b]
}

/// White-relative chart value and Jacobian, with a scaled evaluation when the
/// departure itself is subnormal.
///
/// The chart's chromatic rows scale as `|d|^(-1/10)`, so a subnormal departure has
/// a finite derivative whose direct evaluation divides by a subnormal norm. Evaluate
/// at a scaled departure that is still tiny and rescale the chromatic rows by
/// `s^(1/10)`; the lightness row is constant in this limit.
fn chart_at_departure(departure: WhiteRelativeXyz) -> (Ucs, [[f64; 3]; 3]) {
    let norm = departure
        .to_array()
        .iter()
        .fold(0.0_f64, |largest, value| largest.max(value.abs()));
    if norm > 0.0 && norm < f64::MIN_POSITIVE {
        let scale = 1.0e-100 / norm;
        let scaled = WhiteRelativeXyz::from_array(departure.to_array().map(|value| value * scale));
        let (_, mut rows) = ucs_xyz_jacobian_departure(scaled);
        let factor = libm::pow(scale, 0.1);
        for row in &mut rows[1..] {
            for value in row {
                *value *= factor;
            }
        }
        let (value, _) = ucs_xyz_jacobian_departure(departure);
        (value, rows)
    } else {
        ucs_xyz_jacobian_departure(departure)
    }
}

/// White-relative chart and clip chain at a subnormal shoulder departure.
///
/// The leading shoulder departure is `-(k/2)·c'(x)` per channel. Build a normalized
/// RGB direction from the clip slopes before forming XYZ, so subnormal components do
/// not lose the direction. Evaluate the chart at that normalized departure, keep the
/// clip transform normalized as well, and apply the magnitude and `|d|^(-1/10)`
/// chromatic scaling after the matrix products.
fn shoulder_chain_from_slopes(
    output_space: RgbSpace,
    clip_slope: [f64; 3],
    clip_k_slope: [f64; 3],
    k: f64,
    preclip: [[f64; 3]; 3],
) -> (CompositeJacobian, [f64; 3], [[f64; 3]; 3]) {
    let largest = clip_slope
        .iter()
        .fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let unit = clip_slope.map(|value| value / largest);
    let direction = output_space
        .to_xyz_matrix()
        .mul_vec(unit.map(|value| -value));
    let target = 1.0e-100;
    let scaled = WhiteRelativeXyz::from_array(direction.map(|value| value * target));
    let (_, mut rows) = ucs_xyz_jacobian_departure(scaled);
    let ratio = 0.5 * k * (largest / target);
    let factor = libm::pow(ratio, -0.1);
    let clip_unit = output_space
        .to_xyz_matrix()
        .mul(&Mat3::diag(unit))
        .mul(&output_space.from_xyz_matrix());
    let jacobian_unit = Mat3(rows).mul(&clip_unit).mul(&Mat3(preclip)).0;
    let scaled_clip = factor * largest;
    let jacobian = [
        jacobian_unit[0].map(|value| value * largest),
        jacobian_unit[1].map(|value| value * scaled_clip),
        jacobian_unit[2].map(|value| value * scaled_clip),
    ];
    let k_largest = clip_k_slope
        .iter()
        .fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let jacobian_k = if k_largest > 0.0 {
        let unit_k = clip_k_slope.map(|value| value / k_largest);
        let clip_k_unit = output_space.to_xyz_matrix().mul_vec(unit_k);
        let jacobian_k_unit = Mat3(rows).mul_vec(clip_k_unit);
        let scaled_k = factor * k_largest;
        [
            jacobian_k_unit[0] * k_largest,
            jacobian_k_unit[1] * scaled_k,
            jacobian_k_unit[2] * scaled_k,
        ]
    } else {
        [0.0; 3]
    };
    rows[1] = rows[1].map(|value| value * factor);
    rows[2] = rows[2].map(|value| value * factor);
    (jacobian, jacobian_k, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: f64 = 0.03;

    #[test]
    fn deep_saturated_white_is_a_finite_crossing() {
        let pre = Ucs::new(
            156.23438795679252,
            0.0013351977762181627,
            0.0028669182239574893,
        );
        let point = evaluate(pre, RgbSpace::Srgb, K).expect("strict inverse");
        assert!(
            point.channels.iter().all(|value| *value > 1.0 - K),
            "the fixture is not in the upper shoulder: {:?}",
            point.channels
        );
        let (jacobian, regularity) = match point.derivative {
            CompositeDerivative::Finite {
                jacobian,
                regularity,
                ..
            } => (jacobian, regularity),
            other => panic!("expected a finite derivative, got {other:?}"),
        };
        assert!(
            matches!(
                regularity,
                CompositeRegularity::NeutralCrossing {
                    clip_active: true,
                    ..
                }
            ),
            "the deep shoulder is not the output-neutral crossing: {regularity:?}"
        );
        assert!(
            jacobian.iter().flatten().all(|value| value.is_finite()),
            "the first-order chain is not finite: {jacobian:?}"
        );
        let step = 1e-6;
        for axis in 0..3 {
            let mut plus = pre.to_array();
            let mut minus = pre.to_array();
            plus[axis] += step;
            minus[axis] -= step;
            let plus = evaluate(Ucs::from_array(plus), RgbSpace::Srgb, K).expect("plus");
            let minus = evaluate(Ucs::from_array(minus), RgbSpace::Srgb, K).expect("minus");
            for (channel, row) in jacobian.iter().enumerate() {
                let value = match channel {
                    0 => plus.value.j - minus.value.j,
                    1 => plus.value.a - minus.value.a,
                    _ => plus.value.b - minus.value.b,
                } / (2.0 * step);
                assert!(
                    (row[axis] - value).abs() <= 1e-9,
                    "channel {channel} axis {axis}: analytic {:.9e} vs finite {value:.9e}",
                    row[axis]
                );
            }
        }
    }

    /// Central differences of the post-clip value at `pre`, one column per axis.
    fn value_differences(pre: Ucs, space: RgbSpace, k: f64, step: f64) -> CompositeJacobian {
        let mut out = [[0.0_f64; 3]; 3];
        for axis in 0..3 {
            for sign in [1.0_f64, -1.0] {
                let mut moved = pre.to_array();
                moved[axis] += sign * step;
                let value = point(Ucs::from_array(moved), space, k).value.to_array();
                for row in 0..3 {
                    out[row][axis] += sign * value[row] / (2.0 * step);
                }
            }
        }
        out
    }

    #[test]
    fn underflowed_shoulder_is_an_exact_zero_crossing() {
        let pre = Ucs::new(150.77014677606502, 17.4220473090949, -5.41418398260977);
        let k = 0.005;
        let point = point(pre, RgbSpace::Srgb, k);
        assert!(
            point.channels.iter().all(|value| *value > 1.0 - k),
            "the fixture is not in the upper shoulder: {:?}",
            point.channels
        );
        assert!(
            point.clip_slope.iter().all(|value| *value == 0.0),
            "the fixture's clip slope did not underflow: {:?}",
            point.clip_slope
        );
        let (jacobian, jacobian_k, regularity) = finite(&point);
        assert!(
            matches!(
                regularity,
                CompositeRegularity::NeutralCrossing {
                    clip_active: true,
                    ..
                }
            ),
            "the deep shoulder is not the output-neutral crossing: {regularity:?}"
        );
        assert!(
            jacobian.iter().flatten().all(|value| *value == 0.0),
            "the constant output has a nonzero Jacobian: {jacobian:?}"
        );
        assert!(jacobian_k.iter().all(|value| *value == 0.0));
        for row in value_differences(pre, RgbSpace::Srgb, k, 1e-6) {
            for value in row {
                assert!(value.abs() <= 1e-12, "the value is not constant: {value:e}");
            }
        }
    }

    #[test]
    fn subnormal_shoulder_departures_keep_the_finite_chain() {
        // Rows 385 and 1767 of the LUT composed fit. The first two departures square
        // to zero; the third keeps a subnormal square. The clip slopes stay
        // representable, so the chart's scaled arithmetic must keep the nonzero
        // first-order product instead of returning a zero matrix.
        for (pre, k) in [
            (
                Ucs::new(133.4836356714912, -15.181539588415443, 11.043298953486072),
                0.005,
            ),
            (
                Ucs::new(129.12601332573078, 7.202965504639878, -5.549527744514249),
                0.005,
            ),
            (
                Ucs::new(133.4836356714912, -15.181539588415443, 11.043298953486072),
                0.006,
            ),
        ] {
            let point = point(pre, RgbSpace::Srgb, k);
            assert!(point.channels.iter().all(|value| *value > 1.0 - k));
            assert!(
                point.clip_slope.iter().any(|value| *value != 0.0),
                "the fixture's clip slope fully underflowed: {:?}",
                point.clip_slope
            );
            let departure = point.xyz_departure.to_array();
            let squared: f64 = departure.iter().map(|value| value * value).sum();
            assert!(
                departure.iter().any(|value| *value != 0.0),
                "the fixture's departure fully underflowed: {departure:?}"
            );
            assert!(
                squared < f64::MIN_POSITIVE,
                "the fixture is not in the subnormal-square regime: {squared:e}"
            );
            let (jacobian, jacobian_k, regularity) = finite(&point);
            assert!(
                matches!(
                    regularity,
                    CompositeRegularity::NeutralCrossing {
                        clip_active: true,
                        ..
                    }
                ),
                "the shoulder is not the output-neutral crossing: {regularity:?}"
            );
            assert!(
                jacobian.iter().flatten().all(|value| value.is_finite()),
                "the first-order chain is not finite: {jacobian:?}"
            );
            assert!(
                jacobian.iter().flatten().any(|value| *value != 0.0),
                "the nonzero departure lost the first-order chain: {jacobian:?}"
            );
            assert!(jacobian_k.iter().all(|value| value.is_finite()));
            let expected = scaled_shoulder_reference(&point, RgbSpace::Srgb);
            for (got, want) in jacobian.iter().flatten().zip(expected.iter().flatten()) {
                let scale = got.abs().max(want.abs()).max(1e-300);
                assert!(
                    (got - want).abs() <= 1e-9 * scale,
                    "the scaled chain differs: {got:e} vs {want:e}"
                );
            }
            for row in value_differences(pre, RgbSpace::Srgb, k, 1e-6) {
                for value in row {
                    assert!(value.abs() <= 1e-12, "the value is not constant: {value:e}");
                }
            }
        }
    }

    #[test]
    fn subnormal_shoulder_chain_matches_a_scaled_rgb_reference() {
        let space = RgbSpace::Srgb;
        let k = 0.005;
        for (blue, zero_departure) in [(2.843, false), (2.857, true)] {
            let pre = solve::ucs_of_xyz(space.rgb_linear_to_xyz(Rgb::new(3.2, 3.2, blue)));
            let point = point(pre, space, k);
            assert_eq!(point.clip_slope[0], 0.0);
            assert_eq!(point.clip_slope[1], 0.0);
            assert!(point.clip_slope[2] > 0.0 && point.clip_slope[2] < f64::MIN_POSITIVE);
            assert_eq!(
                point
                    .xyz_departure
                    .to_array()
                    .iter()
                    .all(|value| *value == 0.0),
                zero_departure,
                "the fixture missed its departure regime: {point:?}"
            );

            // Subnormal XYZ can lose RGB direction before normalization.
            let scale = 1.0e-100 / point.clip_slope[2];
            let slopes = point.clip_slope.map(|value| value * scale);
            let departure = WhiteRelativeXyz::from_array(
                space
                    .to_xyz_matrix()
                    .mul_vec(slopes.map(|value| -0.5 * k * value)),
            );
            let (_, rows) = ucs_xyz_jacobian_departure(departure);
            let clip = space
                .to_xyz_matrix()
                .mul(&Mat3::diag(slopes))
                .mul(&space.from_xyz_matrix());
            let mut expected = Mat3(rows).mul(&clip).mul(&Mat3(point.preclip_jacobian)).0;
            let clip_k = space.to_xyz_matrix().mul_vec(
                point
                    .channels
                    .map(|value| soft_clip_k_derivative(value, k) * scale),
            );
            let mut expected_k = Mat3(rows).mul_vec(clip_k);
            // Lightness is degree one; opponent appearance is degree 9/10 at white.
            // At this departure higher-order corrections are below binary64 precision.
            let chromatic_scale = libm::pow(scale, 0.9);
            for row in 0..3 {
                let divisor = if row == 0 { scale } else { chromatic_scale };
                expected[row] = expected[row].map(|value| value / divisor);
                expected_k[row] /= divisor;
            }
            let (actual, actual_k, _) = finite(&point);
            for (got, want) in actual
                .iter()
                .flatten()
                .chain(actual_k.iter())
                .zip(expected.iter().flatten().chain(expected_k.iter()))
            {
                let tolerance = (want.abs() * 1.0e-9).max(4.0 * f64::from_bits(1));
                assert!(
                    got.is_finite() && (got - want).abs() <= tolerance,
                    "the RGB-scaled shoulder chain differs at blue={blue}: {got:e} vs {want:e}"
                );
            }
        }
    }

    /// Chart-and-clip chain evaluated at a scaled departure, then rescaled by the
    /// `|d|^(-1/10)` chromatic derivative law. This is an analytic reference, not a
    /// finite difference of the rounded value.
    fn scaled_shoulder_reference(point: &CompositePoint, space: RgbSpace) -> CompositeJacobian {
        let norm = point
            .xyz_departure
            .to_array()
            .iter()
            .fold(0.0_f64, |largest, value| largest.max(value.abs()));
        assert!(norm > 0.0);
        let scale = 1.0e-100 / norm;
        let departure =
            WhiteRelativeXyz::from_array(point.xyz_departure.to_array().map(|value| value * scale));
        let (_, mut rows) = ucs_xyz_jacobian_departure(departure);
        let factor = libm::pow(scale, 0.1);
        for row in &mut rows[1..] {
            for value in row {
                *value *= factor;
            }
        }
        let clip = space
            .to_xyz_matrix()
            .mul(&Mat3::diag(point.clip_slope))
            .mul(&space.from_xyz_matrix());
        Mat3(rows).mul(&clip).mul(&Mat3(point.preclip_jacobian)).0
    }

    #[test]
    fn finite_chart_shoulder_keeps_the_ordinary_chain() {
        // The same chromatic row with a wider shoulder: the departure square stays
        // above the underflow bound, so the chart Jacobian is finite and the chain is
        // the ordinary product. The product is far below finite-difference resolution,
        // so it is checked against the reconstructed chain, and the value is constant
        // to roundoff.
        let pre = Ucs::new(133.4836356714912, -15.181539588415443, 11.043298953486072);
        let space = RgbSpace::Srgb;
        let point = point(pre, space, K);
        assert!(point.channels.iter().all(|value| *value > 1.0 - K));
        assert!(point.clip_slope.iter().all(|value| *value > 0.0));
        let (jacobian, jacobian_k, regularity) = finite(&point);
        assert!(
            matches!(
                regularity,
                CompositeRegularity::NeutralCrossing {
                    clip_active: true,
                    ..
                }
            ),
            "the shoulder is not the output-neutral crossing: {regularity:?}"
        );
        let clip = space
            .to_xyz_matrix()
            .mul(&Mat3::diag(point.clip_slope))
            .mul(&space.from_xyz_matrix());
        let rows = Mat3(point.forward_jacobian);
        let expected = rows.mul(&clip).mul(&Mat3(point.preclip_jacobian)).0;
        let clip_k = space
            .to_xyz_matrix()
            .mul_vec(point.channels.map(|value| soft_clip_k_derivative(value, K)));
        let expected_k = rows.mul_vec(clip_k);
        for (got, want) in jacobian.iter().flatten().zip(expected.iter().flatten()) {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "the chain changed: {got:e} vs {want:e}"
            );
        }
        for (got, want) in jacobian_k.iter().zip(expected_k.iter()) {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "the k chain changed: {got:e} vs {want:e}"
            );
        }
        assert!(
            jacobian.iter().flatten().any(|value| *value != 0.0),
            "the finite-chain fixture has a zero Jacobian"
        );
        for row in value_differences(pre, space, K, 1e-6) {
            for value in row {
                assert!(value.abs() <= 1e-12, "the value is not constant: {value:e}");
            }
        }
    }

    fn point(pre: Ucs, space: RgbSpace, k: f64) -> CompositePoint {
        evaluate(pre, space, k).expect("strict inverse")
    }

    fn finite(point: &CompositePoint) -> (CompositeJacobian, [f64; 3], CompositeRegularity) {
        match point.derivative {
            CompositeDerivative::Finite {
                jacobian,
                jacobian_k,
                regularity,
            } => (jacobian, jacobian_k, regularity),
            other => panic!("expected a finite derivative, got {other:?}"),
        }
    }

    fn numerical(pre: Ucs, space: RgbSpace, k: f64, step: f64) -> CompositeJacobian {
        let mut out = [[0.0_f64; 3]; 3];
        for axis in 0..3 {
            for sign in [1.0_f64, -1.0] {
                let mut moved = pre.to_array();
                moved[axis] += sign * step;
                let value = point(Ucs::from_array(moved), space, k).value.to_array();
                for row in 0..3 {
                    out[row][axis] += sign * value[row] / (2.0 * step);
                }
            }
        }
        out
    }

    fn worst_gap(analytic: &CompositeJacobian, numerical: &CompositeJacobian) -> f64 {
        let mut worst = 0.0_f64;
        for row in 0..3 {
            for column in 0..3 {
                worst = worst.max((analytic[row][column] - numerical[row][column]).abs());
            }
        }
        worst
    }

    fn channel_spread(channels: [f64; 3]) -> f64 {
        channels.iter().cloned().fold(f64::MIN, f64::max)
            - channels.iter().cloned().fold(f64::MAX, f64::min)
    }

    #[test]
    fn unclipped_neutral_composite_has_the_identity_derivative() {
        for space in [RgbSpace::Srgb, RgbSpace::AdobeRgb] {
            for lightness in [30.0, 50.0, 70.0, 90.0] {
                let pre = Ucs::new(lightness, 0.0, 0.0);
                let point = point(pre, space, K);
                let (jacobian, jacobian_k, regularity) = finite(&point);
                assert_eq!(
                    jacobian,
                    Mat3::IDENTITY.0,
                    "{} at J' {lightness}: {jacobian:?}",
                    space.name()
                );
                assert_eq!(jacobian_k, [0.0; 3]);
                assert!(matches!(
                    regularity,
                    CompositeRegularity::NeutralCrossing {
                        clip_active: false,
                        ..
                    }
                ));
                let value = point.value.to_array();
                let expected = pre.to_array();
                for channel in 0..3 {
                    assert!(
                        (value[channel] - expected[channel]).abs() < 1e-9,
                        "{} at J' {lightness}: {value:?} vs {expected:?}",
                        space.name()
                    );
                }
            }
        }
    }

    #[test]
    fn roundoff_neutral_preclip_takes_the_crossing_limit() {
        for space in [RgbSpace::Srgb, RgbSpace::AdobeRgb] {
            for lightness in [8.0, 99.5] {
                let (neutral, _, regularity) =
                    finite(&point(Ucs::new(lightness, 0.0, 0.0), space, K));
                assert!(
                    matches!(
                        regularity,
                        CompositeRegularity::NeutralCrossing {
                            clip_active: true,
                            ..
                        }
                    ),
                    "{} at J' {lightness}: {regularity:?}",
                    space.name()
                );
                for chroma in [1e-20_f64, -1e-20, 1e-18, -1e-18, 1e-16, -1e-16] {
                    let (jacobian, _, _) =
                        finite(&point(Ucs::new(lightness, chroma, chroma), space, K));
                    for row in 0..3 {
                        for column in 0..3 {
                            assert!(
                                (jacobian[row][column] - neutral[row][column]).abs() < 1e-9,
                                "{} at J' {lightness} chroma {chroma:e}: row {row} column {column}",
                                space.name()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reference_neutral_preserving_spaces_map_the_neutral_to_equal_channels() {
        for space in [RgbSpace::Srgb, RgbSpace::AdobeRgb] {
            for lightness in [14.0, 50.0, 99.5] {
                let point = point(Ucs::new(lightness, 0.0, 0.0), space, K);
                let spread = channel_spread(point.channels);
                assert!(
                    spread.abs() < 1e-14,
                    "{} at J' {lightness}: channels {:?} spread {spread:e}",
                    space.name(),
                    point.channels
                );
            }
        }
        let prophoto = point(Ucs::new(50.0, 0.0, 0.0), RgbSpace::ProPhoto, K);
        assert!(
            channel_spread(prophoto.channels) > 1e-3,
            "ProPhoto keeps the reference neutral chromatic: {:?}",
            prophoto.channels
        );
    }

    #[test]
    fn clipped_neutral_composite_matches_the_best_central_difference_on_the_step_ladder() {
        // C1 crossing: central-difference truncation trades against the value's
        // f64 resolution.
        for space in [RgbSpace::Srgb, RgbSpace::AdobeRgb] {
            for lightness in [8.0, 14.0, 20.0, 99.5] {
                let pre = Ucs::new(lightness, 0.0, 0.0);
                let (jacobian, _, regularity) = finite(&point(pre, space, K));
                let CompositeRegularity::NeutralCrossing {
                    clip_active,
                    clip_slope,
                    chroma_slope,
                } = regularity
                else {
                    panic!("{} at J' {lightness}: {regularity:?}", space.name());
                };
                assert!(clip_active, "{} at J' {lightness}", space.name());
                assert!(clip_slope.is_finite() && chroma_slope.is_finite());
                assert_eq!(jacobian[1][1], chroma_slope);
                assert_eq!(jacobian[2][2], chroma_slope);
                assert_eq!(jacobian[1][2], 0.0);
                assert_eq!(jacobian[2][1], 0.0);
                assert!(jacobian[0][0].is_finite());

                let mut best = f64::INFINITY;
                let mut best_step = 0.0_f64;
                for step in [1e-3, 3e-4, 1e-4, 3e-5, 1e-5, 1e-6] {
                    let gap = worst_gap(&jacobian, &numerical(pre, space, K, step));
                    println!(
                        "{} J' {lightness} step {step:e}: worst |analytic - central| {gap:e}",
                        space.name()
                    );
                    if gap < best {
                        best = gap;
                        best_step = step;
                    }
                }
                println!(
                    "{} J' {lightness}: best step {best_step:e} worst |analytic - central| {best:e}",
                    space.name()
                );
                assert!(
                    best < 1e-6,
                    "{} at J' {lightness}: best gap {best:e} at step {best_step:e}",
                    space.name()
                );
            }
        }
    }

    #[test]
    fn dark_neutral_stays_achromatic_on_both_value_sides() {
        let base = point(Ucs::new(8.0, 0.0, 0.0), RgbSpace::Srgb, K);
        assert_eq!(base.value.a, 0.0);
        assert_eq!(base.value.b, 0.0);
        let (jacobian, _, _) = finite(&base);
        for h in [1e-5, 1e-6] {
            let plus = point(Ucs::new(8.0, h, 0.0), RgbSpace::Srgb, K).value;
            let minus = point(Ucs::new(8.0, -h, 0.0), RgbSpace::Srgb, K).value;
            let right = (plus.a - base.value.a) / h;
            let left = (base.value.a - minus.a) / h;
            assert!(
                (right - jacobian[1][1]).abs() < 1e-6,
                "h {h:e}: right {right:e} vs slope {:e}",
                jacobian[1][1]
            );
            assert!(
                (left - jacobian[1][1]).abs() < 1e-6,
                "h {h:e}: left {left:e} vs slope {:e}",
                jacobian[1][1]
            );
            assert!(
                (right - left).abs() < 1e-6,
                "h {h:e}: right {right:e} vs left {left:e}"
            );
        }
    }

    #[test]
    fn clipped_neutral_chroma_slope_is_not_the_zeroed_inverse_factor() {
        let pre = Ucs::new(14.0, 0.0, 0.0);
        let (jacobian, _, regularity) = finite(&point(pre, RgbSpace::Srgb, K));
        let CompositeRegularity::NeutralCrossing {
            clip_slope,
            chroma_slope,
            ..
        } = regularity
        else {
            panic!("expected the crossing, got {regularity:?}");
        };
        assert!((0.0..1.0).contains(&clip_slope), "clip slope {clip_slope}");
        assert!(
            (0.0..1.0).contains(&chroma_slope),
            "chroma slope {chroma_slope}"
        );
        assert_eq!(jacobian[1][1], chroma_slope);
        assert_eq!(jacobian[2][2], chroma_slope);
        assert_eq!(jacobian[1][2], 0.0);
        assert_eq!(jacobian[2][1], 0.0);
        let numerical = numerical(pre, RgbSpace::Srgb, K, 1e-5);
        assert!(
            (numerical[1][1] - chroma_slope).abs() < 1e-6,
            "central difference {} vs slope {chroma_slope}",
            numerical[1][1]
        );
    }

    #[test]
    fn smooth_composite_matches_central_differences() {
        for pre in [Ucs::new(80.78, 22.3, 8.49), Ucs::new(45.0, -12.0, 20.0)] {
            let point = point(pre, RgbSpace::Srgb, K);
            let (jacobian, _, regularity) = finite(&point);
            assert_eq!(regularity, CompositeRegularity::Smooth);
            let numerical = numerical(pre, RgbSpace::Srgb, K, 1e-6);
            let mut worst = 0.0_f64;
            for row in 0..3 {
                for column in 0..3 {
                    let scale = numerical[row][column].abs().max(0.1);
                    worst =
                        worst.max((jacobian[row][column] - numerical[row][column]).abs() / scale);
                }
            }
            println!("smooth {pre:?}: worst relative |analytic - central| {worst:e}");
            assert!(worst < 1e-3, "{pre:?}: {worst:e}");
            let rendered = crate::clip::output_encode_clip(pre, RgbSpace::Srgb, K);
            let value = point.value.to_array();
            let rendered = rendered.to_array();
            for channel in 0..3 {
                assert!(
                    (value[channel] - rendered[channel]).abs() < 1e-9,
                    "{pre:?}: {value:?} vs {rendered:?}"
                );
            }
        }
    }

    #[test]
    fn clipped_neutral_derivative_in_k_matches_central_differences() {
        let step = 1e-6;
        for lightness in [8.0, 14.0, 99.5] {
            let pre = Ucs::new(lightness, 0.0, 0.0);
            let (_, jacobian_k, _) = finite(&point(pre, RgbSpace::Srgb, K));
            let forward = point(pre, RgbSpace::Srgb, K + step).value.to_array();
            let backward = point(pre, RgbSpace::Srgb, K - step).value.to_array();
            for channel in 0..3 {
                let analytic = jacobian_k[channel];
                let numerical = (forward[channel] - backward[channel]) / (2.0 * step);
                println!(
                    "J' {lightness} channel {channel}: analytic {analytic:.9e} central {numerical:.9e}"
                );
                assert!(
                    (analytic - numerical).abs() < 1e-5,
                    "J' {lightness} channel {channel}: {analytic} vs {numerical}"
                );
            }
        }
    }

    #[test]
    fn infeasible_preclip_is_typed() {
        for pre in [
            Ucs::new(0.0, 0.0, 0.0),
            Ucs::new(-1.0, 0.0, 0.0),
            Ucs::new(crate::solve::J_PRIME_MAX, 0.0, 0.0),
        ] {
            let failure = evaluate(pre, RgbSpace::Srgb, K).expect_err("infeasible");
            assert!(matches!(
                failure.kind,
                crate::domain_penalty::DomainViolationKind::Lightness { .. }
            ));
        }
    }

    #[test]
    fn neutral_preclip_with_a_non_preserving_space_keeps_the_zero_chroma_derivative() {
        let pre = Ucs::new(92.0, 0.0, 0.0);
        let point = point(pre, RgbSpace::ProPhoto, K);
        let (jacobian, _, regularity) = finite(&point);
        assert_eq!(regularity, CompositeRegularity::NeutralInverse);
        let numerical = numerical(pre, RgbSpace::ProPhoto, K, 1e-6);
        for row in 0..3 {
            assert_eq!(jacobian[row][1], 0.0, "row {row} column 1");
            assert_eq!(jacobian[row][2], 0.0, "row {row} column 2");
            assert!(
                (jacobian[row][0] - numerical[row][0]).abs() < 1e-4,
                "row {row}: {} vs central difference {}",
                jacobian[row][0],
                numerical[row][0]
            );
        }
        assert!(jacobian[0][0].is_finite() && jacobian[0][0] != 0.0);
    }

    #[test]
    fn chromatic_preclip_to_a_near_neutral_postclip_has_a_finite_derivative() {
        let space = RgbSpace::ProPhoto;
        let white = space.xyz_to_rgb_linear(solve::reference_white());
        let scale = 0.745;
        let unclip = |x: f64| {
            let inverse = |u: f64| 0.5 * libm::log((1.0 + u) / (1.0 - u));
            if x > 1.0 - K {
                (1.0 - K) + K * inverse((x - (1.0 - K)) / K)
            } else if x < K {
                K - K * inverse((K - x) / K)
            } else {
                x
            }
        };
        // The 1e-12 blue offset keeps the post-clip appearance off the neutral axis.
        let pre_xyz = space.rgb_linear_to_xyz(Rgb::new(
            unclip(scale * white.r),
            unclip(scale * white.g),
            unclip(scale * white.b) + 1e-12,
        ));
        let pre = solve::ucs_of_xyz(pre_xyz);
        assert!(
            pre.a != 0.0 || pre.b != 0.0,
            "the pre-clip point is chromatic: {pre:?}"
        );
        let point = point(pre, space, K);
        println!(
            "case C: pre chroma {:.6e}, post chroma {:.6e}",
            pre.a.abs().max(pre.b.abs()),
            point.value.a.abs().max(point.value.b.abs())
        );
        assert!(point.value.a.abs() < 1e-8 && point.value.b.abs() < 1e-8);
        assert!(point.value.a != 0.0 || point.value.b != 0.0);
        let (jacobian, jacobian_k, regularity) = finite(&point);
        assert_eq!(regularity, CompositeRegularity::Smooth);
        assert!(jacobian.iter().flatten().all(|value| value.is_finite()));
        assert!(jacobian_k.iter().all(|value| value.is_finite()));
        assert!(
            jacobian.iter().flatten().any(|value| value.abs() > 1e-3),
            "the near-neutral chroma derivative is steep: {jacobian:?}"
        );
    }

    #[test]
    fn clipped_white_witness_has_a_finite_value_and_jacobian() {
        let pre = Ucs::from_array([
            f64::from_bits(0x405c_801c_f3cc_8976),
            f64::from_bits(0xbfd5_7b9c_d494_e898),
            f64::from_bits(0xc019_b669_ea83_58f4),
        ]);
        let point = point(pre, RgbSpace::Srgb, K);
        let (jacobian, jacobian_k, regularity) = finite(&point);
        assert_eq!(regularity, CompositeRegularity::Smooth);
        // High-precision reference for the documented neutral convention and the
        // exact upper-tail deficits in target/numerical-centered-prior-v5.
        assert!((point.value.a - -3.443_340_054_941_9e-13).abs() < 1e-17);
        assert!((point.value.b - -1.093_066_009_629_2e-13).abs() < 1e-17);
        assert!(point.value.j.is_finite());
        assert!(jacobian.iter().flatten().all(|value| value.is_finite()));
        assert!(jacobian_k.iter().all(|value| value.is_finite()));
        assert!(jacobian.iter().flatten().any(|value| *value != 0.0));
        let numerical = numerical(pre, RgbSpace::Srgb, K, 1e-6);
        assert!(
            worst_gap(&jacobian, &numerical) < 1e-13,
            "analytic {jacobian:?} vs central {numerical:?}"
        );
    }
}
