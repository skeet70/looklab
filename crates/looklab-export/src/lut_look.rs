// SPDX-License-Identifier: AGPL-3.0-or-later
//! Import a community LUT as a `lut_defined` Look (docs/03 §3, docs/02 §3.8).
//! The imported Look is its composition `scene XYZ → encoding → LUT → output →
//! appearance`; nothing is fitted. A pinned measured base is embedded, so evaluation
//! never reads the base at runtime.

#![allow(clippy::needless_range_loop)]

use looklab_color::cam16::ViewingConditions;
use looklab_color::ucs::Ucs;
use looklab_color::{Rgb, RgbSpace, Xyz};
use looklab_model::baseline::is_neutral_baseline;
use looklab_model::domain_penalty::check_published_inverse;
use looklab_model::file::{BaseReference, DeclaredEncoding, LutData, LutDefinition};
use looklab_model::probes;
use looklab_model::{
    ClipFunction, ClipSettings, Composition, CompositionError, Density, Look, LookDocument,
    LookIdentity, ModelError, ProbeCovariance, ProbeScalars, Target, UncertaintyData,
};
use thiserror::Error;

use crate::downstream::{checked_appearance, ucs_to_xyz};
use crate::writer::CubeFile;

#[derive(Debug, Error)]
pub enum LutLookError {
    #[error("cube: {0}")]
    Cube(String),
    #[error("model: {0}")]
    Model(#[from] ModelError),
    #[error("composition: {0}")]
    Composition(#[from] CompositionError),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("a display-referred base Look is required")]
    MissingBase,
}

pub type Result<T, E = LutLookError> = core::result::Result<T, E>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LutLookOptions {
    /// Seed of the density sample points.
    pub seed: u64,
    /// Soft-clip width of the output pin a match renders candidates through.
    pub clip_k: f64,
    /// Absolute KDE weight per `(s, h_in, sqrt(C_in))` bin at which a probe is supported.
    pub density_floor: f64,
}

impl Default for LutLookOptions {
    fn default() -> Self {
        Self {
            seed: 0x6c75_742d_6c6f_6f6b,
            clip_k: 0.005,
            density_floor: 0.01,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DeltaSummary {
    pub probes: usize,
    pub median: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LutLookImport {
    pub document: LookDocument,
    /// Probes in the stored support mask.
    pub supported: usize,
}

pub fn lut_data_from_cube(cube: &CubeFile) -> Result<LutData> {
    let size = cube.lut.size;
    if size > looklab_model::MAX_LUT_SIDE {
        return Err(LutLookError::Cube(format!(
            "LUT_3D_SIZE {size} exceeds {}",
            looklab_model::MAX_LUT_SIDE
        )));
    }
    if cube.lut.shaper.is_some() {
        return Err(LutLookError::Cube(
            "shaped cubes are not supported".to_string(),
        ));
    }
    if !(cube.domain[0].is_finite() && cube.domain[1].is_finite())
        || cube.domain[0] >= cube.domain[1]
    {
        return Err(LutLookError::Cube("invalid DOMAIN_MIN/MAX".to_string()));
    }
    let mut values = Vec::with_capacity(cube.lut.data.len() * 3);
    for value in &cube.lut.data {
        for channel in value {
            if !channel.is_finite() {
                return Err(LutLookError::Cube("non-finite LUT value".to_string()));
            }
            values.push(*channel as f64);
        }
    }
    LutData::new(size, [cube.domain[0]; 3], [cube.domain[1]; 3], values)
        .map_err(LutLookError::Model)
}

/// Stores the LUT, its definition and any pinned measured base as a layer-less Look,
/// with the composed base uncertainty at each probe.
pub fn import_lut_look(
    identity: LookIdentity,
    definition: LutDefinition,
    cube: &CubeFile,
    base_look: Option<&LookDocument>,
    options: LutLookOptions,
) -> Result<LutLookImport> {
    definition.validate()?;
    let lut = lut_data_from_cube(cube)?;
    if lut.record() != definition.lut {
        return Err(LutLookError::Cube(
            "LUT grid does not match the definition".to_string(),
        ));
    }
    let base = if pins_measured_base(&definition.encoding) {
        Some(base_look.ok_or(LutLookError::MissingBase)?.clone())
    } else {
        None
    };
    let method = base.as_ref().map_or_else(Default::default, |base| {
        base.file.uncertainty.probe_uncertainty_method
    });
    let calibration_covariance = base.as_ref().map_or_else(Default::default, |base| {
        base.file.uncertainty.calibration_covariance
    });
    let fit_covariance = base.as_ref().map_or_else(Default::default, |base| {
        base.file.uncertainty.fit_covariance
    });
    let band_factor = base
        .as_ref()
        .map_or_else(Default::default, |base| base.file.uncertainty.band_factor);
    let clip = ClipSettings {
        function: ClipFunction::TanhSoftV1,
        k: options.clip_k,
    };
    let document = LookDocument::from_composition(identity, definition, lut, base, clip)?;
    let uncertainty = match document.target() {
        Ok(target) => Some(composed_uncertainty(&document, &target, options)?),
        Err(CompositionError::Unpinned) => None,
        Err(error) => return Err(error.into()),
    };
    let mut document = match uncertainty {
        Some(uncertainty) => document.with_uncertainty(uncertainty)?,
        None => document,
    };
    document.file.uncertainty.probe_uncertainty_method = method;
    document.file.uncertainty.calibration_covariance = calibration_covariance;
    document.file.uncertainty.fit_covariance = fit_covariance;
    document.file.uncertainty.band_factor = band_factor;
    let supported = document.uncertainty.support.as_ref().map_or(0, |mask| {
        mask.values.iter().filter(|value| **value > 0.5).count()
    });
    Ok(LutLookImport {
        document,
        supported,
    })
}

/// A pinned display-referred base other than the fixed neutral baseline.
fn pins_measured_base(encoding: &DeclaredEncoding) -> bool {
    matches!(
        encoding,
        DeclaredEncoding::DisplayReferred {
            base: base @ BaseReference::Look { .. },
            status,
        } if status.is_pinned() && !is_neutral_baseline(base)
    )
}

/// Support threshold on composed post-clip σ, in ΔE.
const SUPPORT_SIGMA: f64 = 1.5;

/// Sample density at each probe in `(s, h_in, sqrt(C_in))` (docs/02 §5).
/// Only samples whose output is away from the clip shoulders carry density.
fn probe_density(target: &Target<'_>, options: LutLookOptions) -> Vec<f64> {
    const N_EFF: f64 = 500.0;
    let mut informative = Vec::new();
    let mut evaluated = 0_usize;
    for xyz in sample_points(options.seed) {
        let Ok(encoded) = target.encoded(xyz) else {
            continue;
        };
        evaluated += 1;
        if away_from_shoulders(encoded) {
            informative.push(xyz);
        }
    }
    let weight = N_EFF / evaluated.max(1) as f64;
    let density = looklab_fit::sample_density(&informative, weight, options.density_floor);
    probes::v1()
        .probes
        .iter()
        .map(|probe| {
            let input = looklab_model::LookInput::new(probe.xyz);
            density.at(input.s, input.h_in, input.c_in)
        })
        .collect()
}

pub(crate) fn away_from_shoulders(encoded: Rgb) -> bool {
    [encoded.r, encoded.g, encoded.b]
        .iter()
        .map(|value| RgbSpace::Srgb.decode(*value))
        .all(|value| value > 0.06 && value < 0.94)
}

pub(crate) fn sample_points(seed: u64) -> Vec<Xyz> {
    let white = ViewingConditions::reference().white;
    let mut points = Vec::new();

    for step in 0..=240 {
        let s = -10.0 + 15.5 * step as f64 / 240.0;
        let y = 0.18 * libm::pow(2.0, s);
        points.push(Xyz::new(white.x * y, y, white.z * y));
    }

    let patches = looklab_color::chart::colorchecker24_d65();
    for patch in patches {
        for s in [-2.0, -1.0, 0.0, 1.0, 2.0] {
            points.push(patch.xyz.scale(libm::pow(2.0, s)));
        }
    }

    let mut rng = Rng::new(seed);
    let to_xyz = looklab_color::spaces::fgamut_to_xyz_matrix();
    for _ in 0..4096 {
        let rgb = [rng.next_f64(), rng.next_f64(), rng.next_f64()];
        let xyz = Xyz::from_array(to_xyz.mul_vec(rgb));
        let s = -9.0 + 14.0 * rng.next_f64();
        let target = 0.18 * libm::pow(2.0, s);
        let scale = if xyz.y > 1.0e-9 { target / xyz.y } else { 1.0 };
        points.push(xyz.scale(scale));
    }

    points
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x as f64 / u64::MAX as f64
    }
}

/// Per-probe appearance ΔE between two LUT definitions. A document's embedded base
/// takes precedence over the one passed with it.
pub fn definition_delta(
    a: &LookDocument,
    base_a: Option<&LookDocument>,
    b: &LookDocument,
    base_b: Option<&LookDocument>,
) -> Result<DeltaSummary> {
    let composition_a = definition_composition(a, base_a)?;
    let composition_b = definition_composition(b, base_b)?;
    let mut errors = Vec::new();
    for probe in probes::v1().probes {
        let (Ok(ucs_a), Ok(ucs_b)) = (
            composition_a.appearance(probe.xyz),
            composition_b.appearance(probe.xyz),
        ) else {
            continue;
        };
        let delta = delta_e(ucs_a, ucs_b);
        if delta.is_finite() {
            errors.push(delta);
        }
    }
    Ok(summarize(errors))
}

fn definition_composition<'a>(
    document: &'a LookDocument,
    base: Option<&'a LookDocument>,
) -> Result<Composition<'a>> {
    let definition = document
        .file
        .definition
        .as_ref()
        .ok_or(LutLookError::Unsupported("missing definition"))?;
    let lut = document
        .lut
        .as_ref()
        .ok_or(LutLookError::Unsupported("missing stored LUT"))?;
    Ok(Composition::new(
        &definition.encoding,
        definition.output,
        lut,
        document.base.as_deref().or(base),
    )?)
}

pub(crate) fn delta_e(a: Ucs, b: Ucs) -> f64 {
    let dj = a.j - b.j;
    let da = a.a - b.a;
    let db = a.b - b.b;
    (dj * dj + da * da + db * db).sqrt()
}

pub(crate) fn summarize(mut values: Vec<f64>) -> DeltaSummary {
    if values.is_empty() {
        return DeltaSummary::default();
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let at = |fraction: f64| {
        let index = ((values.len() as f64 - 1.0) * fraction).round() as usize;
        values[index]
    };
    DeltaSummary {
        probes: values.len(),
        median: at(0.5),
        p95: at(0.95),
        max: values[values.len() - 1],
    }
}

/// Encoded-code perturbation for the composed Jacobians.
const COVARIANCE_EPSILON: f64 = 1.0e-4;

/// Variance stored for a probe whose uncertainty is missing or non-finite.
/// The support mask keeps it out of matching.
const UNKNOWN_VARIANCE: f64 = 1.0e30;

/// The composition's post-clip covariance at each probe: zero for a scene-referred
/// LUT or the neutral baseline, else the embedded base's covariance propagated
/// through the base's encoding and the LUT.
fn composed_uncertainty(
    document: &LookDocument,
    target: &Target<'_>,
    options: LutLookOptions,
) -> Result<UncertaintyData> {
    let Target::Composition(composition) = target else {
        return Err(LutLookError::Unsupported("a layered target"));
    };
    let base = document.base.as_deref();
    let base_target = composition.base();
    let import_density = probe_density(target, options);
    let probe_set = probes::v1();
    let count = probe_set.probes.len();
    let mut covariance = Vec::with_capacity(count * 9);
    let mut sigma_post = Vec::with_capacity(count);
    let mut post_covariance_states = Vec::with_capacity(count);
    let mut probe_sampling_covariance = Vec::with_capacity(count);
    let band_factor = base.map_or_else(Default::default, |base| base.file.uncertainty.band_factor);
    let mut support = Vec::with_capacity(count);
    let mut density = Vec::with_capacity(count);
    for (index, probe) in probe_set.probes.iter().enumerate() {
        let render_feasible = composition.appearance(probe.xyz).is_ok();
        let import_density = import_density
            .get(index)
            .copied()
            .filter(|value| value.is_finite() && *value >= 0.0);
        let density_supported = import_density.is_some_and(|value| value >= options.density_floor);
        let state = base
            .and_then(|base| base.uncertainty.post_covariance_states.get(index).copied())
            .unwrap_or_default();
        post_covariance_states.push(state);
        let total = if state == looklab_model::file::PostCovarianceState::PartlyClipped {
            None
        } else {
            match (base, base_target) {
                (Some(base), Some(base_target)) => {
                    base_probe_covariance(base, index).and_then(|(values, post_clip)| {
                        let encoded = if post_clip {
                            encoded_jacobian(None, base_target.appearance(probe.xyz).ok()?)?
                        } else {
                            let layers = base.layers.as_ref()?;
                            let appearance =
                                checked_appearance(layers, probe.xyz).ok()?.appearance();
                            encoded_jacobian(Some(layers), appearance)?
                        };
                        let center = base_target.encoded(probe.xyz).ok()?;
                        let jacobian = lut_jacobian(composition, center)?;
                        let transform = |values| sandwich(jacobian, sandwich(encoded, values)?);
                        let sampling = base
                            .uncertainty
                            .probe_sampling_covariance
                            .get(index)
                            .copied()
                            .unwrap_or_default();
                        let sampling = if post_clip {
                            sampling.post
                        } else {
                            sampling.pre
                        };
                        Some((transform(values)?, transform(sampling)?))
                    })
                }
                _ => render_feasible.then_some(([[0.0_f64; 3]; 3], [[0.0_f64; 3]; 3])),
            }
        };
        let known = total.is_some();
        let (total, sampling) = total.unwrap_or_else(|| (unknown_covariance(), [[0.0; 3]; 3]));
        probe_sampling_covariance.push(looklab_model::file::ProbeSamplingCovariance {
            pre: [[0.0; 3]; 3],
            post: sampling,
        });
        let sigma = sigma_of(&total).unwrap_or(f64::MAX);
        let base_supported = base.is_none_or(|base| {
            base.uncertainty
                .support
                .as_ref()
                .and_then(|mask| mask.values.get(index))
                .is_none_or(|value| *value > 0.5)
        });
        let fit_complete =
            base.is_none_or(|base| base.file.uncertainty.fit_covariance.is_complete());
        let accepted = render_feasible
            && known
            && density_supported
            && base_supported
            && fit_complete
            && band_factor.sigma(sigma, &sampling) <= SUPPORT_SIGMA;
        support.push(if accepted { 1.0 } else { 0.0 });
        sigma_post.push(sigma);
        density.push(
            base.and_then(|base| {
                base.uncertainty
                    .density
                    .as_ref()
                    .and_then(|density| density.values.get(index))
                    .copied()
            })
            .or(import_density)
            .unwrap_or(0.0),
        );
        for row in &total {
            covariance.extend_from_slice(row);
        }
    }
    if !post_covariance_states.contains(&looklab_model::file::PostCovarianceState::PartlyClipped) {
        post_covariance_states.clear();
    }
    Ok(UncertaintyData {
        probe_cov_post: Some(ProbeCovariance::new(count, covariance)?),
        post_covariance_states,
        probe_sampling_covariance,
        fit_covariance: base.map_or_else(Default::default, |base| {
            base.file.uncertainty.fit_covariance
        }),
        band_factor,
        probe_sigma_post: Some(ProbeScalars::new(sigma_post)?),
        support: Some(ProbeScalars::new(support)?),
        density: Some(Density::new(density)?),
        ..UncertaintyData::default()
    })
}

/// Whether the covariance describes post-clip appearance; a pre-clip covariance
/// is used only where the base marks the pre-clip value identifiable.
fn base_probe_covariance(base: &LookDocument, index: usize) -> Option<([[f64; 3]; 3], bool)> {
    let uncertainty = &base.uncertainty;
    if let Some(covariance) = &uncertainty.probe_cov_post {
        return covariance_at(covariance, index).map(|values| (values, true));
    }
    let reliable = uncertainty
        .probe_pre_reliable
        .as_ref()
        .and_then(|values| values.values.get(index))
        .is_some_and(|value| *value > 0.5);
    if !reliable {
        return None;
    }
    uncertainty
        .probe_cov
        .as_ref()
        .and_then(|covariance| covariance_at(covariance, index))
        .map(|values| (values, false))
}

fn covariance_at(covariance: &ProbeCovariance, index: usize) -> Option<[[f64; 3]; 3]> {
    let start = index.checked_mul(9)?;
    let values = covariance.values.get(start..start + 9)?;
    let mut out = [[0.0_f64; 3]; 3];
    for row in 0..3 {
        for column in 0..3 {
            out[row][column] = values[row * 3 + column];
        }
    }
    covariance_is_finite(out).then_some(out)
}

/// Derivative of the base's encoded RGB output with respect to its appearance:
/// pre-clip through `clip`'s output clip, else post-clip.
fn encoded_jacobian(clip: Option<&Look>, appearance: Ucs) -> Option<[[f64; 3]; 3]> {
    let mut jacobian = [[0.0_f64; 3]; 3];
    for axis in 0..3 {
        let mut low = [appearance.j, appearance.a, appearance.b];
        let mut high = low;
        low[axis] -= COVARIANCE_EPSILON;
        high[axis] += COVARIANCE_EPSILON;
        let low = Ucs::new(low[0], low[1], low[2]);
        let high = Ucs::new(high[0], high[1], high[2]);
        if clip.is_some()
            && (check_published_inverse(low).is_err() || check_published_inverse(high).is_err())
        {
            return None;
        }
        let low = encoded_code(clip, low);
        let high = encoded_code(clip, high);
        if !low.iter().chain(high.iter()).all(|value| value.is_finite()) {
            return None;
        }
        for row in 0..3 {
            jacobian[row][axis] = (high[row] - low[row]) / (2.0 * COVARIANCE_EPSILON);
        }
    }
    covariance_is_finite(jacobian).then_some(jacobian)
}

fn encoded_code(clip: Option<&Look>, appearance: Ucs) -> [f64; 3] {
    let appearance = match clip {
        Some(look) => look.output_encode(appearance, RgbSpace::Srgb),
        None => appearance,
    };
    let linear = RgbSpace::Srgb.xyz_to_rgb_linear(ucs_to_xyz(appearance));
    [
        RgbSpace::Srgb.encode(linear.r),
        RgbSpace::Srgb.encode(linear.g),
        RgbSpace::Srgb.encode(linear.b),
    ]
}

/// Derivative of the composed appearance with respect to the LUT's input code.
fn lut_jacobian(composition: &Composition<'_>, center: Rgb) -> Option<[[f64; 3]; 3]> {
    let mut jacobian = [[0.0_f64; 3]; 3];
    for axis in 0..3 {
        let mut low = center.to_array();
        let mut high = center.to_array();
        low[axis] -= COVARIANCE_EPSILON;
        high[axis] += COVARIANCE_EPSILON;
        let low = composition
            .appearance_of_code(Rgb::from_array(low))
            .to_array();
        let high = composition
            .appearance_of_code(Rgb::from_array(high))
            .to_array();
        if !low.iter().chain(high.iter()).all(|value| value.is_finite()) {
            return None;
        }
        for row in 0..3 {
            jacobian[row][axis] = (high[row] - low[row]) / (2.0 * COVARIANCE_EPSILON);
        }
    }
    covariance_is_finite(jacobian).then_some(jacobian)
}

fn sandwich(jacobian: [[f64; 3]; 3], covariance: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let mut out = [[0.0_f64; 3]; 3];
    for row in 0..3 {
        for column in 0..3 {
            let mut total = 0.0;
            for i in 0..3 {
                for j in 0..3 {
                    total += jacobian[row][i] * covariance[i][j] * jacobian[column][j];
                }
            }
            out[row][column] = total;
        }
    }
    covariance_is_finite(out).then_some(out)
}

fn covariance_is_finite(covariance: [[f64; 3]; 3]) -> bool {
    covariance
        .iter()
        .all(|row| row.iter().all(|value| value.is_finite()))
}

fn sigma_of(covariance: &[[f64; 3]; 3]) -> Option<f64> {
    let trace = covariance[0][0] + covariance[1][1] + covariance[2][2];
    trace.is_finite().then(|| trace.max(0.0).sqrt())
}

fn unknown_covariance() -> [[f64; 3]; 3] {
    let mut covariance = [[0.0_f64; 3]; 3];
    for (axis, row) in covariance.iter_mut().enumerate() {
        row[axis] = UNKNOWN_VARIANCE;
    }
    covariance
}
