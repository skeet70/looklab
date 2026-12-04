// SPDX-License-Identifier: AGPL-3.0-or-later
//! Standard Student-t density, tail and interval probabilities.
//!
//! The tail is `P(T > t) = I_x(ν/2, 1/2)/2` with `x = ν/(ν + t²)` (Abramowitz & Stegun 26.7.1),
//! and the regularized incomplete beta `I_x(a, b)` uses the continued fraction of A&S 26.5.8,
//! evaluated with the modified Lentz method (Numerical Recipes, 3rd ed., §6.4).

const CF_ITERATIONS: usize = 400;
const CF_TINY: f64 = 1e-300;

/// `ln B(a, b)`.
fn log_beta(a: f64, b: f64) -> f64 {
    libm::lgamma(a) + libm::lgamma(b) - libm::lgamma(a + b)
}

/// Continued fraction of `I_x(a, b)`, convergent for `x < (a + 1)/(a + b + 2)`.
fn beta_fraction(a: f64, b: f64, x: f64) -> f64 {
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < CF_TINY {
        d = CF_TINY;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=CF_ITERATIONS {
        let m = m as f64;
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < CF_TINY {
            d = CF_TINY;
        }
        c = 1.0 + aa / c;
        if c.abs() < CF_TINY {
            c = CF_TINY;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < CF_TINY {
            d = CF_TINY;
        }
        c = 1.0 + aa / c;
        if c.abs() < CF_TINY {
            c = CF_TINY;
        }
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if (delta - 1.0).abs() <= f64::EPSILON {
            break;
        }
    }
    h
}

/// Student-t with `nu > 0` degrees of freedom, unit scale.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StudentT {
    nu: f64,
    /// `ln Γ((ν+1)/2) − ln Γ(ν/2) − ln √(νπ)`.
    log_norm: f64,
}

impl StudentT {
    pub(crate) fn new(nu: f64) -> Self {
        let log_norm = libm::lgamma(0.5 * (nu + 1.0))
            - libm::lgamma(0.5 * nu)
            - 0.5 * libm::log(nu * core::f64::consts::PI);
        Self { nu, log_norm }
    }

    /// `ln` of the density normalization.
    pub(crate) fn log_norm(&self) -> f64 {
        self.log_norm
    }

    pub(crate) fn log_density(&self, t: f64) -> f64 {
        self.log_norm - 0.5 * (self.nu + 1.0) * libm::log1p(t * t / self.nu)
    }

    /// `f'(t)/f(t)`.
    pub(crate) fn score(&self, t: f64) -> f64 {
        -(self.nu + 1.0) * t / (self.nu + t * t)
    }

    /// `ln P(T > t)` for `t ≥ 0`, and `P(T > t)`.
    fn upper_tail(&self, t: f64) -> (f64, f64) {
        debug_assert!(t >= 0.0);
        let a = 0.5 * self.nu;
        let b = 0.5;
        let t2 = t * t;
        if !t2.is_finite() {
            return (f64::NEG_INFINITY, 0.0);
        }
        // `x = ν/(ν + t²)` and `1 − x = t²/(ν + t²)`, each formed without cancellation.
        let one_minus_x = t2 / (self.nu + t2);
        let x = self.nu / (self.nu + t2);
        if x < (a + 1.0) / (a + b + 2.0) {
            let log_x = -libm::log1p(t2 / self.nu);
            let log_one_minus_x = libm::log(one_minus_x);
            let log_front = a * log_x + b * log_one_minus_x - log_beta(a, b);
            let log_tail = log_front + libm::log(beta_fraction(a, b, x))
                - libm::log(a)
                - core::f64::consts::LN_2;
            (log_tail, libm::exp(log_tail))
        } else {
            // `I_x(a, b) = 1 − I_{1−x}(b, a)`.
            let log_front = b * libm::log(one_minus_x) + a * libm::log(x) - log_beta(a, b);
            let complement = libm::exp(log_front) * beta_fraction(b, a, one_minus_x) / b;
            let tail = 0.5 * (1.0 - complement);
            (libm::log(tail), tail)
        }
    }

    /// `ln F(t)`.
    pub(crate) fn log_cdf(&self, t: f64) -> f64 {
        if t < 0.0 {
            self.upper_tail(-t).0
        } else {
            libm::log1p(-self.upper_tail(t).1)
        }
    }

    /// `ln P(T > t)`.
    pub(crate) fn log_survival(&self, t: f64) -> f64 {
        self.log_cdf(-t)
    }

    /// `ln P(a < T < b)` for `a < b`; either end may be infinite.
    pub(crate) fn log_interval(&self, a: f64, b: f64) -> f64 {
        debug_assert!(a < b);
        if a == f64::NEG_INFINITY {
            return self.log_cdf(b);
        }
        if b == f64::INFINITY {
            return self.log_survival(a);
        }
        if a >= 0.0 {
            let (log_a, tail_a) = self.upper_tail(a);
            let (_, tail_b) = self.upper_tail(b);
            log_a + libm::log1p(-tail_b / tail_a)
        } else if b <= 0.0 {
            let (log_b, tail_b) = self.upper_tail(-b);
            let (_, tail_a) = self.upper_tail(-a);
            log_b + libm::log1p(-tail_a / tail_b)
        } else {
            libm::log1p(-(self.upper_tail(-a).1 + self.upper_tail(b).1))
        }
    }
}

#[cfg(test)]
#[allow(clippy::excessive_precision)]
mod tests {
    use super::*;

    /// `(ν, t, P(T ≤ t))` from mpmath `betainc` at 60 digits.
    const CDF: &[(f64, f64, f64)] = &[
        (1.0, -3.0, 0.10241638234956672582),
        (1.0, 0.5, 0.64758361765043327418),
        (2.0, -1.0, 0.21132486540518711775),
        (2.0, 4.0, 0.97140452079103168293),
        (4.0, 0.0, 0.5),
        (4.0, 1.0, 0.8130495168499705575),
        (4.0, -2.0, 0.058058261758407797249),
        (4.0, -10.0, 0.00028100181135799557786),
        (4.0, 25.0, 0.99999240123711834213),
        (6.0, -1.5, 0.09214036807074101551),
        (5.0, 2.570581835636314, 0.97499999999999995405),
    ];

    /// `(t, ln P(T ≤ −t))` for ν = 4, mpmath at 60 digits.
    const FAR_TAIL: &[(f64, f64)] = &[
        (1e3, -26.532415493914327439),
        (1e6, -54.163429943195653392),
        (1e12, -109.42547217504608314),
        (1e40, -367.31500259037919975),
    ];

    /// `(ν, a, b, P(a < T < b))`, mpmath at 60 digits.
    const INTERVAL: &[(f64, f64, f64, f64)] = &[
        (4.0, -3.0, -1.0, 0.16697949911417002886),
        (4.0, -0.5, 2.0, 0.62027675665066056563),
        (4.0, 1.0, 1.25, 0.047230661466797862263),
        (4.0, 5.0, 9.0, 0.0033233006818366230926),
        (6.0, -0.7, 1.9, 0.69184339617877916513),
    ];

    #[test]
    fn cdf_matches_reference_values() {
        for &(nu, t, expected) in CDF {
            let value = libm::exp(StudentT::new(nu).log_cdf(t));
            assert!(
                ((value - expected) / expected).abs() < 1e-13,
                "ν={nu} t={t}: {value} vs {expected}"
            );
        }
    }

    #[test]
    fn far_tails_keep_relative_accuracy() {
        let dist = StudentT::new(4.0);
        for &(t, expected) in FAR_TAIL {
            let lower = dist.log_cdf(-t);
            let upper = dist.log_survival(t);
            assert!(
                (lower - expected).abs() < 1e-13 * expected.abs(),
                "t={t}: {lower}"
            );
            assert!(
                (upper - expected).abs() < 1e-13 * expected.abs(),
                "t={t}: {upper}"
            );
        }
    }

    #[test]
    fn interval_matches_reference_values() {
        for &(nu, a, b, expected) in INTERVAL {
            let value = libm::exp(StudentT::new(nu).log_interval(a, b));
            assert!(((value - expected) / expected).abs() < 1e-13, "({a},{b})");
        }
        let total = libm::exp(StudentT::new(4.0).log_interval(f64::NEG_INFINITY, 1e100));
        assert!((total - 1.0).abs() < 1e-15);
    }

    #[test]
    fn density_integrates_to_the_interval_probability() {
        let dist = StudentT::new(6.0);
        let (a, b) = (-0.7, 1.9);
        let steps = 20_000;
        let h = (b - a) / steps as f64;
        let mut sum = 0.0;
        for i in 0..=steps {
            let w = if i == 0 || i == steps {
                1.0
            } else if i % 2 == 1 {
                4.0
            } else {
                2.0
            };
            sum += w * libm::exp(dist.log_density(a + h * i as f64));
        }
        let simpson = sum * h / 3.0;
        let value = libm::exp(dist.log_interval(a, b));
        assert!(((simpson - value) / value).abs() < 1e-12);
    }
}
