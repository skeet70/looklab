// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fit parameter layout, coordinate bounds and the colorimetric tone centre.

use core::ops::Range;
use looklab_model::basis::{RESIDUAL_COEFS, S_COEFS, TINT_COEFS, TONE_COEFS, TONE_KNOTS};
use looklab_model::{
    ClipSettings, ColorLayer, GrlComponent, Look, Residual, ResidualBasis, Tint, Tone,
};
use std::sync::LazyLock;

pub const GRL_COEFS: usize = looklab_model::look::GRL_COEFS;
const VOLUME_COEFS: usize = looklab_model::basis::VOLUME_COEFS;
/// Fitted Λ coefficients: the volume and core of [`GrlComponent`].
pub const LAMBDA_COEFS: usize = GRL_COEFS - S_COEFS;

/// Three nuisances per image: exposure, `log w_R`, `log w_B`.
pub const NUISANCE_PER_IMAGE: usize = 3;

/// Lower bound of the fitted clip `k`.
pub const CLIP_K_MIN: f64 = 0.005;
/// Upper bound of the fitted clip `k`.
pub const CLIP_K_MAX: f64 = 0.1;

/// The fitted clip coordinate of a physical `k`.
pub(crate) fn clip_coordinate(k: f64) -> f64 {
    k.clamp(CLIP_K_MIN, CLIP_K_MAX)
}

/// Coefficients of [`Tone::colorimetric`], the tone identity-prior mean.
#[derive(Debug, PartialEq)]
pub struct ToneCenter {
    pub c0: f64,
    pub beta: [f64; TONE_COEFS],
}

static TONE_CENTER: LazyLock<ToneCenter> = LazyLock::new(|| {
    let tone = Tone::colorimetric(&TONE_KNOTS).expect("colorimetric tone over the fixed knots");
    let Tone::Spline { c0, beta } = tone else {
        unreachable!("Tone::colorimetric returns a spline");
    };
    ToneCenter { c0, beta }
});

/// Box bound of one fitted coordinate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Bound {
    pub lower: f64,
    pub upper: f64,
}

impl Bound {
    pub(crate) fn project(self, value: f64) -> f64 {
        value.clamp(self.lower, self.upper)
    }

    /// Whether `value` sits on a bound that `gradient` pushes against: a lower bound with
    /// `g ≥ 0` or an upper bound with `g ≤ 0`, i.e. a non-negative KKT multiplier.
    pub(crate) fn binds(self, value: f64, gradient: f64) -> bool {
        (value <= self.lower && gradient >= 0.0) || (value >= self.upper && gradient <= 0.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct Layout {
    pub tone_c0: usize,
    pub tone_beta: Range<usize>,
    pub tint_a: Range<usize>,
    pub tint_b: Range<usize>,
    pub g: Range<usize>,
    pub r: Range<usize>,
    /// Λ's volume and core, model-local coefficients `S_COEFS..GRL_COEFS`.
    pub lambda: Range<usize>,
    /// Λ's `C = 0` plane. Never fitted: it holds a fixed `looklab-look/2` Look's plane and
    /// is zero otherwise.
    pub lambda_plane: Range<usize>,
    pub residual: Range<usize>,
    pub images: Range<usize>,
    pub modes: Range<usize>,
    pub clip: usize,
    pub sigma: Range<usize>,
    pub response: Range<usize>,
    pub total: usize,
    /// Scale on the identity prior curvature; set from `FitOptions::identity_scale`.
    pub identity_scale: f64,
    /// Residual basis of the Look built from `theta`.
    pub residual_basis: ResidualBasis,
}

impl Layout {
    #[cfg(test)]
    pub fn new(n_images: usize, n_modes: usize, n_contributors: usize) -> Self {
        Self::with_response(n_images, n_modes, n_contributors, 0)
    }

    pub fn with_response(
        n_images: usize,
        n_modes: usize,
        n_contributors: usize,
        n_response: usize,
    ) -> Self {
        let tone_c0 = 0;
        let tone_beta = 1..1 + TONE_COEFS;
        let tint_a = tone_beta.end..tone_beta.end + TINT_COEFS;
        let tint_b = tint_a.end..tint_a.end + TINT_COEFS;
        let g = tint_b.end..tint_b.end + GRL_COEFS;
        let r = g.end..g.end + GRL_COEFS;
        let lambda = r.end..r.end + LAMBDA_COEFS;
        let lambda_plane = lambda.end..lambda.end + S_COEFS;
        let residual = lambda_plane.end..lambda_plane.end + RESIDUAL_COEFS;
        let images = residual.end..residual.end + n_images * NUISANCE_PER_IMAGE;
        let modes = images.end..images.end + n_modes;
        let clip = modes.end;
        let sigma = clip + 1..clip + 1 + n_contributors;
        let response = sigma.end..sigma.end + n_response;
        let total = response.end;
        Self {
            tone_c0,
            tone_beta,
            tint_a,
            tint_b,
            g,
            r,
            lambda,
            lambda_plane,
            residual,
            images,
            modes,
            clip,
            sigma,
            response,
            total,
            identity_scale: 1.0,
            residual_basis: ResidualBasis::Tapered,
        }
    }

    pub fn image(&self, image: usize) -> Range<usize> {
        let start = self.images.start + image * NUISANCE_PER_IMAGE;
        start..start + NUISANCE_PER_IMAGE
    }

    /// Global index of Λ's model-local coefficient 0; `lambda` starts at local `S_COEFS`.
    pub(crate) fn lambda_origin(&self) -> usize {
        self.lambda.start - S_COEFS
    }

    pub fn sigma_of(&self, contributor: usize) -> usize {
        self.sigma.start + contributor
    }

    pub fn mode_of(&self, index: usize) -> usize {
        self.modes.start + index
    }

    /// The tone identity-prior mean.
    pub(crate) fn tone_center(&self) -> &'static ToneCenter {
        &TONE_CENTER
    }

    /// Prior mean of `global`; zero outside the tone layer.
    pub(crate) fn identity_mean(&self, global: usize) -> f64 {
        if global == self.tone_c0 {
            self.tone_center().c0
        } else if self.tone_beta.contains(&global) {
            self.tone_center().beta[global - self.tone_beta.start]
        } else {
            0.0
        }
    }

    /// Box bound of `global`: `β ≥ 0` on the tone increments and `[CLIP_K_MIN, CLIP_K_MAX]` on
    /// the clip.
    pub(crate) fn bound(&self, global: usize) -> Option<Bound> {
        if self.tone_beta.contains(&global) {
            Some(Bound {
                lower: 0.0,
                upper: f64::INFINITY,
            })
        } else if global == self.clip {
            Some(Bound {
                lower: CLIP_K_MIN,
                upper: CLIP_K_MAX,
            })
        } else {
            None
        }
    }

    /// Projects every bounded coordinate of `theta` onto its bound.
    pub(crate) fn project(&self, theta: &mut [f64]) {
        for global in self.tone_beta.clone().chain(core::iter::once(self.clip)) {
            if let (Some(bound), Some(value)) = (self.bound(global), theta.get_mut(global)) {
                *value = bound.project(*value);
            }
        }
    }

    /// Rewrites the Look coefficients of legacy native certification endpoints.
    /// A `theta` too short to hold them is left for the caller's length check.
    pub(crate) fn upgrade_legacy_look(theta: &mut [f64]) {
        let layout = Self::with_response(0, 0, 0, 0);
        if theta.len() < layout.residual.start {
            return;
        }
        theta[layout.lambda.start..layout.lambda_plane.end].rotate_left(S_COEFS);
        theta[layout.lambda_plane.clone()].fill(0.0);
        for global in layout.tone_beta.clone() {
            let eta = theta[global];
            theta[global] = if legacy_sigmoid(eta) < f64::EPSILON {
                0.0
            } else {
                legacy_softplus(eta)
            };
        }
    }

    pub fn look(&self, theta: &[f64]) -> Look {
        let mut beta = [0.0_f64; TONE_COEFS];
        beta.copy_from_slice(&theta[self.tone_beta.clone()]);
        // Every step is projected onto `β ≥ 0`, so `Tone::spline` cannot reject these.
        let tone = Tone::spline(theta[self.tone_c0], beta).unwrap_or(Tone::Colorimetric);
        let component = |range: Range<usize>| GrlComponent {
            plane: theta[range.start..range.start + S_COEFS].to_vec(),
            volume: theta[range.start + S_COEFS..range.start + S_COEFS + VOLUME_COEFS].to_vec(),
            core: theta[range.start + S_COEFS + VOLUME_COEFS..range.end].to_vec(),
        };
        Look {
            tone,
            tint: Tint {
                a: theta[self.tint_a.clone()].to_vec(),
                b: theta[self.tint_b.clone()].to_vec(),
            },
            color: ColorLayer {
                g: component(self.g.clone()),
                r: component(self.r.clone()),
                lambda: GrlComponent {
                    plane: theta[self.lambda_plane.clone()].to_vec(),
                    volume: theta[self.lambda.start..self.lambda.start + VOLUME_COEFS].to_vec(),
                    core: theta[self.lambda.start + VOLUME_COEFS..self.lambda.end].to_vec(),
                },
            },
            residual: Residual {
                values: theta[self.residual.clone()].to_vec(),
                basis: self.residual_basis,
            },
            clip: ClipSettings::default_v1(),
        }
    }
}

fn legacy_softplus(eta: f64) -> f64 {
    if eta > 30.0 {
        eta + libm::exp(-eta)
    } else {
        libm::log1p(libm::exp(eta))
    }
}

fn legacy_sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + libm::exp(-x))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Tone,
    Tint,
    G,
    R,
    Lambda,
    Residual,
    Nuisance,
    ResponseTone,
    ResponseTint,
    ResponseChroma,
    ResponseHue,
    ResponseLightness,
    ResponseWb,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub struct Params {
    pub layout: Layout,
    pub theta: Vec<f64>,
}

impl Params {
    pub fn initial(layout: Layout, contributor_count: usize) -> Self {
        let mut theta = vec![0.0_f64; layout.total];
        theta[layout.tone_c0] = layout.tone_center().c0;
        theta[layout.tone_beta.clone()].copy_from_slice(&layout.tone_center().beta);
        if let Some(slot) = theta.get_mut(layout.clip) {
            *slot = 0.03;
        }
        for contributor in 0..contributor_count {
            let slot = layout.sigma_of(contributor);
            theta[slot] = libm::log(1.5);
        }
        Self { layout, theta }
    }

    pub fn look(&self) -> Look {
        self.layout.look(&self.theta)
    }

    pub fn clip_k(&self) -> f64 {
        self.theta[self.layout.clip]
    }

    pub fn image(&self, index: usize) -> [f64; NUISANCE_PER_IMAGE] {
        let range = self.layout.image(index);
        [
            self.theta[range.start],
            self.theta[range.start + 1],
            self.theta[range.start + 2],
        ]
    }

    pub fn mode_offset(&self, index: usize) -> f64 {
        self.theta[self.layout.mode_of(index)]
    }

    pub fn sigma(&self, contributor: usize) -> f64 {
        libm::exp(self.theta[self.layout.sigma_of(contributor)])
    }
}
