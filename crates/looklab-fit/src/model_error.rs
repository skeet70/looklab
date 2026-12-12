// SPDX-License-Identifier: AGPL-3.0-or-later
//! Body-held-out model error for the published uncertainty path (docs/02 §5).

use looklab_color::RgbSpace;
use looklab_color::linalg::Mat3;
use looklab_color::ucs::{Ucs, delta_e_ucs};
use looklab_model::basis::C_MAX;
use looklab_model::realization::{ControlResponseModel, ControlValue};
use looklab_model::{Look, LookInput};
use looklab_schema::ControlKey;

use crate::hierarchical::BodyGroup;
use crate::problem::Problem;
use crate::types::{FitImage, FitOptions, ImageIntent, ProbeUncertainty, Result};
use crate::uncertainty::student_t_95;

pub const MODEL_HUE_BINS: usize = 12;
pub const MODEL_S_BINS: usize = 6;
pub const MODEL_S_MIN: f64 = -12.0;
pub const MODEL_S_MAX: f64 = 6.0;
pub const MODEL_C_BINS: usize = 4;
const MODEL_IMAGE_FOLDS: usize = 8;
const MODEL_ENCODINGS: usize = RgbSpace::ALL.len();

type CellMoment = [[f64; 3]; 3];

fn zero_moment() -> CellMoment {
    [[0.0; 3]; 3]
}

fn identity_moment(value: f64) -> CellMoment {
    let mut out = zero_moment();
    for (index, row) in out.iter_mut().enumerate() {
        row[index] = value;
    }
    out
}

fn outer_moment(vector: [f64; 3]) -> CellMoment {
    core::array::from_fn(|i| core::array::from_fn(|j| vector[i] * vector[j]))
}

fn moment_add(left: CellMoment, right: CellMoment) -> CellMoment {
    core::array::from_fn(|i| core::array::from_fn(|j| left[i][j] + right[i][j]))
}

fn moment_sub(left: CellMoment, right: CellMoment) -> CellMoment {
    core::array::from_fn(|i| core::array::from_fn(|j| left[i][j] - right[i][j]))
}

fn moment_scale(moment: CellMoment, scale: f64) -> CellMoment {
    core::array::from_fn(|i| core::array::from_fn(|j| moment[i][j] * scale))
}

fn moment_trace(moment: CellMoment) -> f64 {
    moment[0][0] + moment[1][1] + moment[2][2]
}

fn sample_covariance(vectors: &[[f64; 3]], mean: [f64; 3]) -> Option<CellMoment> {
    if vectors.len() < 2 {
        return None;
    }
    let count = vectors.len() as f64;
    let mut out = zero_moment();
    for vector in vectors {
        let delta = [
            vector[0] - mean[0],
            vector[1] - mean[1],
            vector[2] - mean[2],
        ];
        for i in 0..3 {
            for j in 0..3 {
                out[i][j] += delta[i] * delta[j];
            }
        }
    }
    for row in &mut out {
        for value in row {
            *value /= count - 1.0;
        }
    }
    Some(out)
}

/// Jacobi rotations for a real symmetric 3x3 matrix (Golub & Van Loan, Matrix
/// Computations, 4th ed., §8.5; eqs. 8.5.1 and 8.5.3; max-offdiagonal selection §8.5.3).
fn symmetric_eigen(moment: CellMoment) -> ([f64; 3], Mat3) {
    let mut a: CellMoment =
        core::array::from_fn(|i| core::array::from_fn(|j| 0.5 * (moment[i][j] + moment[j][i])));
    let mut vectors = identity_moment(1.0);
    for _ in 0..20 {
        let candidates: [(usize, usize); 3] = [(0, 1), (0, 2), (1, 2)];
        let (p, q) = candidates
            .into_iter()
            .max_by(|left, right| {
                a[left.0][left.1]
                    .abs()
                    .total_cmp(&a[right.0][right.1].abs())
            })
            .unwrap_or((0, 1));
        let off = a[p][q];
        if off.abs() <= 1e-14 * (a[p][p].abs() + a[q][q].abs() + 1.0) {
            break;
        }
        let theta = 0.5 * libm::atan2(2.0 * off, a[q][q] - a[p][p]);
        let cosine = libm::cos(theta);
        let sine = libm::sin(theta);
        let mut rotation = Mat3::IDENTITY;
        rotation.0[p][p] = cosine;
        rotation.0[p][q] = sine;
        rotation.0[q][p] = -sine;
        rotation.0[q][q] = cosine;
        a = rotation.transpose().mul(&Mat3(a)).mul(&rotation).0;
        vectors = Mat3(vectors).mul(&rotation).0;
    }
    ([a[0][0], a[1][1], a[2][2]], Mat3(vectors))
}

fn project_psd(moment: CellMoment) -> CellMoment {
    let (values, vectors) = symmetric_eigen(moment);
    vectors
        .mul(&Mat3::diag(values.map(|value| value.max(0.0))))
        .mul(&vectors.transpose())
        .0
}

/// Spectral clipping of the discrepancy in the cap-whitened coordinates
/// (Golub & Van Loan, Matrix Computations, 4th ed., §8.7, symmetric definite eigenproblem).
fn bound_discrepancy(moment: CellMoment, prior: CellMoment) -> (CellMoment, bool) {
    let scale = prior.iter().flatten().map(|x| x.abs()).fold(0.0, f64::max);
    if scale == 0.0 {
        return (prior, moment != prior);
    }
    let (values, vectors) = symmetric_eigen(moment_scale(prior, 1.0 / scale));
    let roots = values.map(|value| (value.max(0.0) * scale).sqrt());
    let rotated = vectors.transpose().mul(&Mat3(moment)).mul(&vectors);
    let mut null_violation = false;
    let whitened = core::array::from_fn(|i| {
        core::array::from_fn(|j| {
            if roots[i] > 0.0 && roots[j] > 0.0 {
                rotated.0[i][j] / roots[i] / roots[j]
            } else {
                null_violation |= rotated.0[i][j] != 0.0;
                0.0
            }
        })
    });
    let (values, directions) = symmetric_eigen(whitened);
    if !null_violation && values.iter().all(|&value| value <= 1.0) {
        return (moment, false);
    }
    let transform = vectors.mul(&Mat3::diag(roots)).mul(&directions);
    let bounded = transform
        .mul(&Mat3::diag(values.map(|value| value.clamp(0.0, 1.0))))
        .mul(&transform.transpose())
        .0;
    (bounded, true)
}

fn transport_moment(inverse: Mat3, moment: CellMoment) -> CellMoment {
    let transported = inverse.mul(&Mat3(moment)).mul(&inverse.transpose()).0;
    core::array::from_fn(|i| {
        core::array::from_fn(|j| 0.5 * (transported[i][j] + transported[j][i]))
    })
}

/// Replace singular values of the inverse clip Jacobian above 1 with 1
/// (Golub & Van Loan, Matrix Computations, 4th ed., §2.4).
fn bound_transport(
    inverse: Mat3,
    model_post: CellMoment,
    transported: CellMoment,
    prior: CellMoment,
) -> (CellMoment, bool) {
    let (squared, vectors) = symmetric_eigen(inverse.transpose().mul(&inverse).0);
    if squared.iter().all(|&value| value <= 1.0) {
        return (transported, false);
    }
    let scaling = Mat3::diag(squared.map(|value| 1.0 / value.max(1.0).sqrt()));
    let unit_inverse = inverse
        .mul(&vectors)
        .mul(&scaling)
        .mul(&vectors.transpose());
    let unit_moment = transport_moment(unit_inverse, model_post);
    bound_discrepancy(transported, moment_add(prior, unit_moment))
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelErrorField {
    /// Post-clip UCS second moment of the mean Look response, per encoding and cell.
    pub post: Vec<[[f64; 3]; 3]>,
    /// True where the cell has independent held-out mean-response evidence.
    pub evidence: Vec<bool>,
    /// Diagnostic root of the mean held-out body mean-response energy per encoding and cell.
    pub held_out_mean_rms: Vec<f64>,
    /// Independent body estimates contributing to each encoding/cell.
    pub bodies: Vec<usize>,
    /// Independent image units contributing to each encoding/cell.
    pub repeats: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control_exclusions: Vec<FoldControlExclusion>,
}

impl ModelErrorField {
    pub fn empty() -> Self {
        let entries = MODEL_ENCODINGS * MODEL_HUE_BINS * MODEL_S_BINS * MODEL_C_BINS;
        Self {
            post: vec![zero_moment(); entries],
            evidence: vec![false; entries],
            held_out_mean_rms: vec![0.0; entries],
            bodies: vec![0; entries],
            repeats: vec![0; entries],
            control_exclusions: Vec::new(),
        }
    }

    pub fn at(&self, input: &LookInput, space: RgbSpace) -> [[f64; 3]; 3] {
        self.post[post_index(input, space)]
    }

    pub fn evidence_at(&self, input: &LookInput, space: RgbSpace) -> bool {
        self.evidence[post_index(input, space)]
    }

    pub fn radial(&self, input: &LookInput, space: RgbSpace) -> f64 {
        moment_trace(self.post[post_index(input, space)])
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldControlExclusionReason {
    NoReferenceCapture,
    NoCaptureAtValue(ControlValue),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FoldControlExclusion {
    pub fold: usize,
    pub control: ControlKey,
    pub reason: FoldControlExclusionReason,
    /// Held-out captures with at least one excluded render.
    pub excluded_captures: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedHoldout {
    NoReservedUnit,
    NoUsableCapture,
    OneHeldOutCapture,
    NoRepeatedCell,
    NoOtherBody,
    ConditionalRefitFailed,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BodyHoldoutEvidence {
    pub body: looklab_schema::BodyId,
    pub reserved_units: usize,
    pub captures: usize,
    pub supported_cells: usize,
    pub single_capture_cells: usize,
    pub singleton_points: Vec<SingletonHoldoutPoint>,
    pub unsupported: Option<UnsupportedHoldout>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SingletonHoldoutPoint {
    /// Index into the encoding-specific field.
    pub post_index: usize,
    pub residual_mean: [f64; 3],
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HoldoutDiscrepancy {
    pub field: ModelErrorField,
    pub bodies: Vec<BodyHoldoutEvidence>,
}

fn encoding_index(space: RgbSpace) -> usize {
    match space {
        RgbSpace::Srgb => 0,
        RgbSpace::AdobeRgb => 1,
        RgbSpace::Rec2020 => 2,
        RgbSpace::DisplayP3 => 3,
        RgbSpace::ProPhoto => 4,
    }
}

pub fn post_index(input: &LookInput, space: RgbSpace) -> usize {
    encoding_index(space) * MODEL_HUE_BINS * MODEL_S_BINS * MODEL_C_BINS + cell(input)
}

pub fn cell(input: &LookInput) -> usize {
    region(input.s, input.h_in) * MODEL_C_BINS + color_cell(input.c_in)
}

/// Region index: 12 hue bins of 30 degrees, 6 exposure bins over [-12, 6].
pub fn region(s: f64, hue_degrees: f64) -> usize {
    let hue = hue_degrees % 360.0;
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    let hue_bin = ((hue / 30.0).floor() as usize).min(MODEL_HUE_BINS - 1);
    let span = (MODEL_S_MAX - MODEL_S_MIN) / MODEL_S_BINS as f64;
    let s_bin =
        (((s - MODEL_S_MIN) / span).floor() as isize).clamp(0, MODEL_S_BINS as isize - 1) as usize;
    hue_bin * MODEL_S_BINS + s_bin
}

pub fn region_center(index: usize) -> (f64, f64) {
    let hue = (index / MODEL_S_BINS) as f64 * 30.0 + 15.0;
    let span = (MODEL_S_MAX - MODEL_S_MIN) / MODEL_S_BINS as f64;
    let s = MODEL_S_MIN + (index % MODEL_S_BINS) as f64 * span + 0.5 * span;
    (s, hue)
}

fn color_cell(c: f64) -> usize {
    (((c / C_MAX) * MODEL_C_BINS as f64).floor() as isize).clamp(0, MODEL_C_BINS as isize - 1)
        as usize
}

fn equivalent_images(a: &FitImage, b: &FitImage) -> bool {
    a.transform == b.transform
        && a.exposure_hint.to_bits() == b.exposure_hint.to_bits()
        && a.trust_weight.to_bits() == b.trust_weight.to_bits()
        && a.sample_trust == b.sample_trust
        && a.exposure_mode == b.exposure_mode
        && a.contributor == b.contributor
        && a.intent == b.intent
        && a.settings == b.settings
        && a.samples == b.samples
}

fn compare_optional<T: ?Sized>(
    left: Option<&T>,
    right: Option<&T>,
    compare: impl FnOnce(&T, &T) -> core::cmp::Ordering,
) -> core::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => compare(left, right),
        (None, None) => core::cmp::Ordering::Equal,
        (None, Some(_)) => core::cmp::Ordering::Less,
        (Some(_), None) => core::cmp::Ordering::Greater,
    }
}

fn compare_f32s(
    left: impl IntoIterator<Item = f32>,
    right: impl IntoIterator<Item = f32>,
) -> core::cmp::Ordering {
    left.into_iter()
        .map(f32::to_bits)
        .cmp(right.into_iter().map(f32::to_bits))
}

fn compare_sample_trust(left: Option<&[f32]>, right: Option<&[f32]>) -> core::cmp::Ordering {
    compare_optional(left, right, |left, right| {
        compare_f32s(left.iter().copied(), right.iter().copied())
    })
}

fn compare_image_weights(
    left: Option<&crate::types::ImageWeights>,
    right: Option<&crate::types::ImageWeights>,
) -> core::cmp::Ordering {
    compare_optional(left, right, |left, right| {
        left.trust_weight
            .to_bits()
            .cmp(&right.trust_weight.to_bits())
            .then_with(|| left.duplicates.cmp(&right.duplicates))
            .then_with(|| {
                compare_sample_trust(left.sample_trust.as_deref(), right.sample_trust.as_deref())
            })
    })
}

fn compare_images(left: &FitImage, right: &FitImage) -> core::cmp::Ordering {
    let a = left.samples.header();
    let b = right.samples.header();
    left.exposure_mode
        .cmp(&right.exposure_mode)
        .then_with(|| left.contributor.cmp(&right.contributor))
        .then_with(|| (left.intent as u8).cmp(&(right.intent as u8)))
        .then_with(|| left.settings.iter().cmp(right.settings.iter()))
        .then_with(|| {
            left.exposure_hint
                .to_bits()
                .cmp(&right.exposure_hint.to_bits())
        })
        .then_with(|| {
            left.trust_weight
                .to_bits()
                .cmp(&right.trust_weight.to_bits())
        })
        .then_with(|| {
            compare_sample_trust(left.sample_trust.as_deref(), right.sample_trust.as_deref())
        })
        .then_with(|| {
            compare_image_weights(
                left.stage_weights.native_body.as_ref(),
                right.stage_weights.native_body.as_ref(),
            )
        })
        .then_with(|| {
            compare_image_weights(
                left.stage_weights.native_look.as_ref(),
                right.stage_weights.native_look.as_ref(),
            )
        })
        .then_with(|| {
            compare_image_weights(
                left.stage_weights.published_body.as_ref(),
                right.stage_weights.published_body.as_ref(),
            )
        })
        .then_with(|| {
            left.transform
                .0
                .iter()
                .flatten()
                .map(|value| value.to_bits())
                .cmp(
                    right
                        .transform
                        .0
                        .iter()
                        .flatten()
                        .map(|value| value.to_bits()),
                )
        })
        .then_with(|| {
            (
                a.n,
                a.input_space as u8,
                a.output_space as u8,
                a.wb_multipliers.map(f32::to_bits),
                a.cct_hint_k.to_bits(),
                a.exposure_hint_ev.to_bits(),
                a.prep_version.get(),
                a.prior_transform_version.get(),
            )
                .cmp(&(
                    b.n,
                    b.input_space as u8,
                    b.output_space as u8,
                    b.wb_multipliers.map(f32::to_bits),
                    b.cct_hint_k.to_bits(),
                    b.exposure_hint_ev.to_bits(),
                    b.prep_version.get(),
                    b.prior_transform_version.get(),
                ))
        })
        .then_with(|| {
            a.rerender_group
                .as_ref()
                .map(|group| group.as_bytes())
                .cmp(&b.rerender_group.as_ref().map(|group| group.as_bytes()))
        })
        .then_with(|| {
            a.prep_params_hash
                .as_bytes()
                .cmp(b.prep_params_hash.as_bytes())
        })
        .then_with(|| {
            compare_f32s(
                left.samples.in_rgb().iter().flatten().copied(),
                right.samples.in_rgb().iter().flatten().copied(),
            )
        })
        .then_with(|| {
            compare_f32s(
                left.samples.out_rgb().iter().flatten().copied(),
                right.samples.out_rgb().iter().flatten().copied(),
            )
        })
        .then_with(|| {
            compare_f32s(
                left.samples.density_w().iter().copied(),
                right.samples.density_w().iter().copied(),
            )
        })
        .then_with(|| {
            left.samples
                .flags()
                .iter()
                .map(|flag| flag.bits())
                .cmp(right.samples.flags().iter().map(|flag| flag.bits()))
        })
}

fn fold_images<'a>(
    images: &[FitImage],
    indices: &[usize],
    rows: Option<&[crate::problem::RowModel<'a>]>,
) -> (Vec<FitImage>, Option<Vec<crate::problem::RowModel<'a>>>) {
    let selected: Vec<_> = indices.iter().map(|&index| images[index].clone()).collect();
    let mut kept: Vec<usize> = Vec::new();
    for mut unit in image_units(&selected, |image| image.samples.header().rerender_group) {
        unit.sort_unstable_by(|left, right| compare_images(&selected[*left], &selected[*right]));
        for index in unit {
            let image = &selected[index];
            let group = image.samples.header().rerender_group;
            if group.is_some()
                && kept.iter().any(|&other| {
                    let other_image = &selected[other];
                    rows.is_none_or(|rows| {
                        let a = rows[indices[index]];
                        let b = rows[indices[other]];
                        a.clip_k == b.clip_k && a.group == b.group && a.firmware == b.firmware
                    }) && other_image.samples.header().rerender_group == group
                        && equivalent_images(image, other_image)
                })
            {
                continue;
            }
            kept.push(index);
        }
    }
    let selected_rows = rows.map(|rows| kept.iter().map(|&index| rows[indices[index]]).collect());
    let selected = kept
        .into_iter()
        .map(|index| selected[index].clone())
        .collect();
    (selected, selected_rows)
}

#[derive(Clone, Copy)]
struct ImageRegion {
    mean: [f64; 3],
    within: Option<CellMoment>,
}

#[derive(Clone, Copy)]
struct BodyRegion {
    mean: [f64; 3],
    /// From independently repeated image units.
    mean_covariance: Option<CellMoment>,
    /// Used when there is no independent repeat.
    within_image: Option<CellMoment>,
    repeats: usize,
}

impl BodyRegion {
    fn from_units(units: &[ImageRegion]) -> Option<Self> {
        if units.is_empty() {
            return None;
        }
        let count = units.len() as f64;
        let mean: [f64; 3] = core::array::from_fn(|channel| {
            units.iter().map(|unit| unit.mean[channel]).sum::<f64>() / count
        });
        if units.len() < 2 {
            return Some(Self {
                mean,
                mean_covariance: None,
                within_image: units[0].within,
                repeats: 1,
            });
        }
        let covariance = sample_covariance(
            &units.iter().map(|unit| unit.mean).collect::<Vec<_>>(),
            mean,
        )
        .map(|covariance| moment_scale(covariance, 1.0 / count));
        Some(Self {
            mean,
            mean_covariance: covariance,
            within_image: None,
            repeats: units.len(),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct RegionAccum {
    sum: [f64; 3],
    outer: CellMoment,
    weight: f64,
    weight_sq: f64,
}

impl RegionAccum {
    fn add(&mut self, residual: [f64; 3], weight: f64) {
        if weight <= 0.0 {
            return;
        }
        for i in 0..3 {
            self.sum[i] += weight * residual[i];
            for j in 0..3 {
                self.outer[i][j] += weight * residual[i] * residual[j];
            }
        }
        self.weight += weight;
        self.weight_sq += weight * weight;
    }

    fn finish(&self) -> Option<ImageRegion> {
        if self.weight <= 0.0 {
            return None;
        }
        let weight = self.weight;
        let mean = self.sum.map(|sum| sum / weight);
        let denominator = weight - self.weight_sq / weight;
        let within = if denominator > 1e-12 {
            let covariance: CellMoment = core::array::from_fn(|i| {
                core::array::from_fn(|j| {
                    (self.outer[i][j] - self.sum[i] * self.sum[j] / weight) / denominator
                })
            });
            Some(project_psd(covariance))
        } else {
            None
        };
        Some(ImageRegion { mean, within })
    }
}

fn image_units<K: Eq + std::hash::Hash>(
    images: &[FitImage],
    key: impl Fn(&FitImage) -> Option<K>,
) -> Vec<Vec<usize>> {
    let mut indices = std::collections::HashMap::new();
    let mut units: Vec<Vec<usize>> = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let unit = key(image).map_or(units.len(), |key| {
            *indices.entry(key).or_insert(units.len())
        });
        if unit == units.len() {
            units.push(vec![index]);
        } else {
            units[unit].push(index);
        }
    }
    units
}

#[derive(PartialEq, Eq, Hash)]
enum FoldGroup {
    Holdout(crate::HoldoutGroupId),
    Rerender(looklab_samples::RerenderGroupId),
}

fn fold_units(images: &[FitImage]) -> Vec<Vec<usize>> {
    image_units(images, |image| {
        image.holdout_group.map(FoldGroup::Holdout).or_else(|| {
            image
                .samples
                .header()
                .rerender_group
                .map(FoldGroup::Rerender)
        })
    })
}

fn image_folds(images: &[FitImage]) -> Vec<Vec<usize>> {
    let units = fold_units(images);
    if units.len() < 2 {
        return Vec::new();
    }
    // Three units per fold when possible, two for smaller pools; one-unit folds
    // only when the pool cannot give a held-out fit and an independent repeat.
    let count = if units.len() >= 6 {
        (units.len() / 3).min(MODEL_IMAGE_FOLDS)
    } else if units.len() >= 4 {
        (units.len() / 2).min(MODEL_IMAGE_FOLDS)
    } else {
        units.len()
    };
    let mut folds = Vec::with_capacity(count);
    for index in 0..count {
        let start = index * units.len() / count;
        let end = (index + 1) * units.len() / count;
        if start == end {
            continue;
        }
        let mut fold_images = Vec::new();
        for unit in &units[start..end] {
            fold_images.extend(unit.iter().copied());
        }
        folds.push(fold_images);
    }
    folds
}

fn fold_control_model(
    model: &ControlResponseModel,
    kept: &[FitImage],
    held: &mut Vec<FitImage>,
    fold: usize,
    exclusions: &mut Vec<FoldControlExclusion>,
) -> Option<ControlResponseModel> {
    let training: Vec<_> = kept
        .iter()
        .filter(|image| {
            image.intent == ImageIntent::Native
                && image.trust_weight > 0.0
                && image
                    .sample_trust
                    .as_ref()
                    .is_none_or(|weights| weights.iter().any(|weight| *weight > 0.0))
        })
        .collect();
    let controls: std::collections::BTreeMap<_, _> = model
        .controls
        .iter()
        .map(|control| (&control.key, &control.default))
        .chain(
            model
                .wb
                .controls
                .iter()
                .map(|control| (&control.key, &control.default)),
        )
        .collect();
    let units = image_units(held, FitImage::capture_key);
    let mut missing_reference = false;
    for (&key, &default) in &controls {
        if !training
            .iter()
            .any(|image| image.settings.get(key).unwrap_or(default) == default)
        {
            missing_reference = true;
            exclusions.push(FoldControlExclusion {
                fold,
                control: key.clone(),
                reason: FoldControlExclusionReason::NoReferenceCapture,
                excluded_captures: units.len(),
            });
        }
    }
    if missing_reference {
        held.clear();
        return None;
    }

    let mut supported = std::collections::BTreeMap::new();
    let mut discard = vec![false; held.len()];
    for (key, default) in controls {
        let fitted: std::collections::HashSet<_> = training
            .iter()
            .flat_map(|image| model.value_weights(key, &image.settings))
            .filter(|(_, weight)| *weight != 0.0)
            .map(|(value, _)| value)
            .collect();
        let mut missing_values = std::collections::BTreeMap::new();
        for (index, image) in held.iter().enumerate() {
            let value = image.settings.get(key).unwrap_or(default);
            if value == default {
                continue;
            }
            let weights = model.value_weights(key, &image.settings);
            if weights.is_empty()
                || weights
                    .iter()
                    .any(|(value, weight)| *weight != 0.0 && !fitted.contains(value))
            {
                discard[index] = true;
                missing_values
                    .entry(value.clone())
                    .or_insert_with(Vec::new)
                    .push(index);
            }
        }
        for (value, affected) in missing_values {
            exclusions.push(FoldControlExclusion {
                fold,
                control: key.clone(),
                reason: FoldControlExclusionReason::NoCaptureAtValue(value),
                excluded_captures: units
                    .iter()
                    .filter(|unit| unit.iter().any(|index| affected.contains(index)))
                    .count(),
            });
        }
        supported.insert(key, fitted);
    }
    let mut index = 0;
    held.retain(|_| {
        let keep = !discard[index];
        index += 1;
        keep
    });
    if held.is_empty() {
        return None;
    }
    let mut restricted = model.clone();
    for control in &mut restricted.controls {
        control.values.retain(|value| {
            supported
                .get(&control.key)
                .is_some_and(|values| values.contains(&value.value))
        });
    }
    for control in &mut restricted.wb.controls {
        control.values.retain(|value| {
            supported
                .get(&control.key)
                .is_some_and(|values| values.contains(&value.value))
        });
    }
    Some(restricted)
}

/// Normal-body-mean delta method: `(B-1)S²/σ² ~ χ²_{B-1}`, `Var(S²)≈2σ⁴/(B-1)`;
/// the Student-t multiplier is finite-B inflation, approximate for heavy tails.
fn variance_upper_factor(count: f64) -> f64 {
    1.0 + student_t_95(count - 1.0) * (2.0 / (count - 1.0)).sqrt()
}

fn body_point(bodies: &[BodyRegion]) -> f64 {
    let count = bodies.len() as f64;
    bodies
        .iter()
        .map(|body| moment_trace(outer_moment(body.mean)))
        .sum::<f64>()
        / count
}

#[derive(Clone, Copy)]
enum CellClass {
    Supported(CellMoment),
    Local(CellMoment),
    Unknown,
}

fn cell_estimate(bodies: &[BodyRegion]) -> CellClass {
    let count = bodies.len() as f64;
    if bodies.len() == 1 {
        let body = bodies[0];
        let coherent = outer_moment(body.mean);
        if let Some(covariance) = body.mean_covariance {
            let t = student_t_95(body.repeats as f64 - 1.0);
            CellClass::Supported(moment_add(coherent, moment_scale(covariance, t * t)))
        } else if let Some(within) = body.within_image {
            CellClass::Local(moment_add(coherent, within))
        } else {
            CellClass::Unknown
        }
    } else {
        let mean: [f64; 3] = core::array::from_fn(|channel| {
            bodies.iter().map(|body| body.mean[channel]).sum::<f64>() / count
        });
        let between = sample_covariance(
            &bodies.iter().map(|body| body.mean).collect::<Vec<_>>(),
            mean,
        )
        .unwrap_or_else(zero_moment);
        let sampling = bodies.iter().fold(zero_moment(), |mut sum, body| {
            if let Some(covariance) = body.mean_covariance {
                sum = moment_add(sum, covariance);
            }
            sum
        });
        let sampling = moment_scale(sampling, 1.0 / count);
        let t = student_t_95(count - 1.0);
        let factor = variance_upper_factor(count);
        let coherent = outer_moment(mean);
        let excess = project_psd(moment_sub(moment_scale(between, factor), sampling));
        // Sampling covariance of the grand mean, separate from heterogeneity.
        let mean_uncertainty = moment_scale(sampling, t * t / count);
        CellClass::Supported(project_psd(moment_add(
            moment_add(coherent, excess),
            mean_uncertainty,
        )))
    }
}

fn model_error_diag() -> bool {
    std::env::var_os("LOOKLAB_MODEL_ERROR_DIAG").is_some()
}

fn cohort_cell_estimate(bodies: &[BodyRegion]) -> CellClass {
    let mut moment = zero_moment();
    let mut supported = 0;
    for body in bodies {
        if let Some(covariance) = body.mean_covariance {
            let t = student_t_95(body.repeats as f64 - 1.0);
            moment = moment_add(
                moment,
                moment_add(outer_moment(body.mean), moment_scale(covariance, t * t)),
            );
            supported += 1;
        }
    }
    if supported > 0 {
        CellClass::Supported(moment_scale(moment, 1.0 / f64::from(supported)))
    } else if !bodies.is_empty() {
        CellClass::Local(moment_scale(
            bodies.iter().fold(zero_moment(), |sum, body| {
                moment_add(sum, outer_moment(body.mean))
            }),
            1.0 / bodies.len() as f64,
        ))
    } else {
        CellClass::Unknown
    }
}

#[derive(Clone, Copy)]
enum DiscrepancyTerm {
    Legacy,
    LegacyWithControlExclusions,
    Cohort,
    Transfer,
}

pub(crate) struct DiscrepancyAccumulator {
    term: DiscrepancyTerm,
    cells: Vec<Vec<BodyRegion>>,
    bodies: Vec<BodyHoldoutEvidence>,
}

impl DiscrepancyAccumulator {
    pub(crate) fn cohort() -> Self {
        Self::new(DiscrepancyTerm::Cohort)
    }

    pub(crate) fn transfer() -> Self {
        Self::new(DiscrepancyTerm::Transfer)
    }

    fn new(term: DiscrepancyTerm) -> Self {
        Self {
            term,
            cells: vec![Vec::new(); MODEL_ENCODINGS * MODEL_HUE_BINS * MODEL_S_BINS * MODEL_C_BINS],
            bodies: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn score(
        &mut self,
        body: &looklab_schema::BodyId,
        images: &[FitImage],
        rows: &[crate::problem::RowModel<'_>],
        indices: &[usize],
        reserved_units: usize,
        look: &Look,
        options: &FitOptions,
        clip_k: f64,
        sigma: &[(crate::ContributorId, f64)],
    ) -> Result<()> {
        let (images, rows) = fold_images(images, indices, Some(rows));
        let captures = image_units(&images, FitImage::capture_key).len();
        let mut supported_cells = 0;
        let mut singleton_points = Vec::new();
        if !images.is_empty() {
            let regions = score_held_images(
                &images,
                rows.as_deref(),
                look,
                None,
                options,
                clip_k,
                sigma,
                CaptureGrouping::Capture,
            )?;
            for (index, units) in regions.iter().enumerate() {
                if let Some(region) = BodyRegion::from_units(units) {
                    if region.repeats >= 2 {
                        supported_cells += 1;
                    } else {
                        singleton_points.push(SingletonHoldoutPoint {
                            post_index: index,
                            residual_mean: region.mean,
                        });
                    }
                    self.cells[index].push(region);
                }
            }
        }
        let single_capture_cells = singleton_points.len();
        let unsupported = if reserved_units == 0 {
            Some(UnsupportedHoldout::NoReservedUnit)
        } else if supported_cells > 0 {
            None
        } else if single_capture_cells == 0 {
            Some(UnsupportedHoldout::NoUsableCapture)
        } else if captures == 1 {
            Some(UnsupportedHoldout::OneHeldOutCapture)
        } else {
            Some(UnsupportedHoldout::NoRepeatedCell)
        };
        self.bodies.push(BodyHoldoutEvidence {
            body: body.clone(),
            reserved_units,
            captures,
            supported_cells,
            single_capture_cells,
            singleton_points,
            unsupported,
        });
        Ok(())
    }

    pub(crate) fn unavailable(
        &mut self,
        body: &looklab_schema::BodyId,
        images: &[FitImage],
        indices: &[usize],
        reserved_units: usize,
        reason: UnsupportedHoldout,
    ) {
        self.bodies.push(BodyHoldoutEvidence {
            body: body.clone(),
            reserved_units,
            captures: {
                let mut known = std::collections::HashSet::new();
                let mut unknown = 0;
                for &index in indices {
                    if let Some(key) = images[index].capture_key() {
                        known.insert(key);
                    } else {
                        unknown += 1;
                    }
                }
                known.len() + unknown
            },
            supported_cells: 0,
            single_capture_cells: 0,
            singleton_points: Vec::new(),
            unsupported: Some(reason),
        });
    }

    pub(crate) fn finish(self) -> Result<HoldoutDiscrepancy> {
        Ok(HoldoutDiscrepancy {
            field: finalize_field(&self.cells, self.term)?,
            bodies: self.bodies,
        })
    }
}

pub(crate) fn fit_transfer_look(
    images: &[FitImage],
    rows: &[crate::problem::RowModel<'_>],
    kept: &[usize],
    options: &FitOptions,
    clip_k: f64,
    pin: &ConditionalHoldout<'_>,
) -> Result<Look> {
    let (images, rows) = fold_images(images, kept, Some(rows));
    let mut remaining = options.sweep_budget;
    let result = crate::fit::run_look_only_rows(
        &images,
        options,
        None,
        clip_k,
        rows.as_deref().expect("family fold rows"),
        None,
        None,
        None,
        Some(pin.lambdas),
        None,
        true,
        pin.sigma,
        &mut remaining,
        crate::fit::ProbeRequest::Defer(&mut None),
    )?;
    if result.final_state.is_none() {
        return Err(crate::types::FitError::HeldOutRefitNotConverged);
    }
    Ok(result.look)
}

/// K-fold over whole bodies or whole images, conditioning held nuisances on the
/// kept Look; variance is squared coherent mean plus inflated body-to-body heterogeneity.
pub fn estimate_model_error(
    images: &[FitImage],
    groups: &[BodyGroup],
    model: Option<&ControlResponseModel>,
    options: &FitOptions,
    clip_k: f64,
) -> Result<ModelErrorField> {
    estimate_model_error_impl(images, groups, model, options, clip_k, None)
}

pub(crate) struct ConditionalHoldout<'a> {
    pub sigma: &'a [(crate::ContributorId, f64)],
    pub lambdas: crate::StageLambdas,
}

pub(crate) fn estimate_family_model_error(
    images: &[FitImage],
    groups: &[BodyGroup],
    options: &FitOptions,
    clip_k: f64,
    realization_rows: &[crate::problem::RowModel<'_>],
) -> Result<ModelErrorField> {
    estimate_model_error_impl(
        images,
        groups,
        None,
        options,
        clip_k,
        Some(realization_rows),
    )
}

#[derive(Clone, Copy)]
enum CaptureGrouping {
    Fold,
    Capture,
}

#[allow(clippy::too_many_arguments)]
fn score_held_images(
    images: &[FitImage],
    rows: Option<&[crate::problem::RowModel<'_>]>,
    look: &Look,
    model: Option<&ControlResponseModel>,
    options: &FitOptions,
    clip_k: f64,
    sigma: &[(crate::ContributorId, f64)],
    grouping: CaptureGrouping,
) -> Result<Vec<Vec<ImageRegion>>> {
    let problem = match rows {
        Some(rows) => Problem::new_with_rows(images, rows, options),
        None => Problem::new_with(images, model, options),
    }?;
    let conditioned = if let Some(rows) = rows {
        crate::fit::condition_nuisances_with_rows(images, options, look, clip_k, sigma, rows)
    } else {
        crate::fit::condition_nuisances(images, options, look, model, clip_k)
    }?;
    if !conditioned.converged {
        tracing::info!(
            accepted = conditioned.accepted,
            attempts = conditioned.attempts,
            damping = conditioned.damping,
            last_step = conditioned.last_step,
            gradient_max = conditioned.gradient_max,
            "held-out nuisance conditioning did not converge"
        );
        return Err(crate::types::FitError::HeldOutRefitNotConverged);
    }
    let mut params = crate::fit::params_from_look(&problem, look);
    if let Some(rows) = rows {
        crate::fit::seed_row_responses(&problem, &mut params, rows);
    } else if let Some(model) = model {
        crate::fit::seed_response_params(&problem, &mut params, model);
        crate::fit::seed_mode_params(&problem, &mut params, model);
    }
    for (index, nuisance) in conditioned.images.iter().enumerate() {
        let range = params.layout.image(index);
        params.theta[range.start] = nuisance.exposure;
        params.theta[range.start + 1] = nuisance.wb_log_r;
        params.theta[range.start + 2] = nuisance.wb_log_b;
    }
    params.theta[params.layout.clip] = crate::layout::clip_coordinate(clip_k);
    let realized: Vec<Look> = (0..images.len())
        .map(|index| problem.realized_look(&params, index))
        .collect::<Result<_>>()?;
    let cells = MODEL_HUE_BINS * MODEL_S_BINS * MODEL_C_BINS;
    let mut accum: Vec<Vec<RegionAccum>> = (0..images.len())
        .map(|_| vec![RegionAccum::default(); cells])
        .collect();
    for sample in &problem.samples {
        if sample.observation.censored() {
            continue;
        }
        let index = sample.image as usize;
        let context = problem.image_ctx(&params, index);
        let xyz = looklab_color::Xyz::from_array(context.transform.mul_vec([
            sample.rgb[0] * context.wb_r * context.exposure_scale,
            sample.rgb[1] * context.exposure_scale,
            sample.rgb[2] * context.wb_b * context.exposure_scale,
        ]));
        let input = LookInput::new(xyz);
        let (prediction, _, _) = crate::predict::predict_only(
            &realized[index],
            &context,
            sample.rgb,
            rows.map_or(clip_k, |rows| rows[index].clip_k),
            &sample.target,
        )
        .map_err(|_| crate::types::FitError::ModelErrorFailed)?;
        let target = &sample.target.ucs;
        let residual = [
            prediction.j - target.j,
            prediction.a - target.a,
            prediction.b - target.b,
        ];
        accum[index][cell(&input)].add(residual, sample.weight.max(0.0));
    }
    let image_regions: Vec<Vec<Option<ImageRegion>>> = accum
        .iter()
        .map(|regions| regions.iter().map(RegionAccum::finish).collect())
        .collect();
    let units = match grouping {
        CaptureGrouping::Fold => fold_units(images),
        CaptureGrouping::Capture => image_units(images, FitImage::capture_key),
    };
    let mut regions = vec![Vec::new(); MODEL_ENCODINGS * cells];
    for (indexed, unit_regions) in regions.iter_mut().enumerate() {
        let encoding = indexed / cells;
        let cell = indexed % cells;
        for unit in &units {
            let mut means = Vec::new();
            let mut within: Option<CellMoment> = None;
            for image_index in unit {
                if encoding_index(problem.images[*image_index].space) != encoding {
                    continue;
                }
                if let Some(region) = image_regions[*image_index][cell] {
                    means.push(region.mean);
                    if let Some(value) = region.within
                        && within.is_none_or(|current| moment_trace(value) > moment_trace(current))
                    {
                        within = Some(value);
                    }
                }
            }
            if means.is_empty() {
                continue;
            }
            let count = means.len() as f64;
            let mean = core::array::from_fn(|channel| {
                means.iter().map(|value| value[channel]).sum::<f64>() / count
            });
            unit_regions.push(ImageRegion { mean, within });
        }
    }
    Ok(regions)
}

fn estimate_model_error_impl(
    images: &[FitImage],
    groups: &[BodyGroup],
    model: Option<&ControlResponseModel>,
    options: &FitOptions,
    clip_k: f64,
    realization_rows: Option<&[crate::problem::RowModel<'_>]>,
) -> Result<ModelErrorField> {
    if images.is_empty() {
        return Err(crate::types::FitError::NoImages);
    }
    let bins = MODEL_HUE_BINS * MODEL_S_BINS;
    let cells = bins * MODEL_C_BINS;
    let body_holdouts = groups
        .iter()
        .filter(|group| !group.images.is_empty())
        .count()
        >= 2;
    let folds = if body_holdouts {
        groups
            .iter()
            .filter(|group| !group.images.is_empty())
            .map(|group| group.images.clone())
            .collect()
    } else {
        image_folds(images)
    };
    if folds.is_empty() {
        return Err(crate::types::FitError::NoModelErrorEvidence);
    }
    let mut per_cell: Vec<Vec<BodyRegion>> = vec![Vec::new(); MODEL_ENCODINGS * cells];
    let mut single_body_units = (!body_holdouts).then(|| vec![Vec::new(); MODEL_ENCODINGS * cells]);
    let mut failed = false;
    let mut not_converged = false;
    let mut workspace = crate::fit::FoldWorkspace::default();
    let mut control_exclusions = Vec::new();
    for (fold_index, held) in folds.iter().enumerate() {
        let _fold = tracing::info_span!("model_error_fold", fold = fold_index).entered();
        let kept_indices: Vec<_> = (0..images.len())
            .filter(|index| !held.contains(index))
            .collect();
        let (kept, kept_rows) = fold_images(images, &kept_indices, realization_rows);
        tracing::info!(
            folds = folds.len(),
            held_body = body_holdouts
                .then(|| {
                    groups
                        .iter()
                        .filter(|group| !group.images.is_empty())
                        .nth(fold_index)
                        .map(|group| group.body.as_str())
                })
                .flatten(),
            held_images = held.len(),
            kept_images = kept.len(),
            "held-out fold started"
        );
        if kept.is_empty() {
            if model_error_diag() {
                eprintln!("model_error fold {fold_index}: kept set empty");
            }
            tracing::info!(outcome = "kept-empty", "held-out fold finished");
            failed = true;
            continue;
        }
        let (mut held_images, held_rows) = fold_images(images, held, realization_rows);
        let restricted = model.and_then(|model| {
            fold_control_model(
                model,
                &kept,
                &mut held_images,
                fold_index,
                &mut control_exclusions,
            )
        });
        if held_images.is_empty() {
            tracing::info!(outcome = "held-empty", "held-out fold finished");
            continue;
        }
        let model = restricted.as_ref();
        let result = if let Some(rows) = kept_rows.as_deref() {
            let mut remaining = options.sweep_budget;
            crate::fit::run_look_only_rows(
                &kept,
                options,
                None,
                clip_k,
                rows,
                None,
                None,
                None,
                None,
                None,
                true,
                &[],
                &mut remaining,
                crate::fit::ProbeRequest::Defer(&mut None),
            )
            .map(|result| {
                (
                    result.look,
                    None,
                    result.final_state.is_some(),
                    result.evaluations,
                    None,
                )
            })
        } else {
            workspace.run_quick(&kept, options, model).map(|result| {
                (
                    result.look,
                    result.control_response,
                    result.diagnostics.converged,
                    result.diagnostics.evaluations,
                    Some(result.diagnostics.final_cost),
                )
            })
        };
        let Ok((look, response, converged, evaluations, cost)) = result else {
            if model_error_diag() {
                eprintln!("model_error fold {fold_index}: kept quick fit failed");
            }
            tracing::info!(outcome = "kept-fit-error", "held-out fold finished");
            failed = true;
            continue;
        };
        if model_error_diag() {
            eprintln!(
                "model_error fold {fold_index}: kept converged={converged} cost={} evaluations={evaluations}",
                cost.unwrap_or(f64::NAN),
            );
        }
        if !converged {
            tracing::info!(outcome = "kept-fit-not-converged", "held-out fold finished");
            not_converged = true;
            continue;
        }
        let learned = response.as_ref().map(|fit| &fit.model).or(model);
        let unit_regions = match score_held_images(
            &held_images,
            held_rows.as_deref(),
            &look,
            learned,
            options,
            clip_k,
            &[],
            CaptureGrouping::Fold,
        ) {
            Ok(regions) => regions,
            Err(crate::types::FitError::HeldOutRefitNotConverged) => {
                not_converged = true;
                continue;
            }
            Err(_) => {
                failed = true;
                continue;
            }
        };
        for (indexed, unit_regions) in unit_regions.into_iter().enumerate() {
            if let Some(all_units) = single_body_units.as_mut() {
                all_units[indexed].extend(unit_regions);
            } else if let Some(body) = BodyRegion::from_units(&unit_regions) {
                per_cell[indexed].push(body);
            }
        }
        tracing::info!(outcome = "complete", "held-out fold finished");
    }
    if failed {
        return Err(crate::types::FitError::ModelErrorFailed);
    }
    if not_converged {
        return Err(crate::types::FitError::HeldOutRefitNotConverged);
    }
    if let Some(units_by_cell) = single_body_units {
        for (indexed, units) in units_by_cell.iter().enumerate() {
            if let Some(body) = BodyRegion::from_units(units) {
                per_cell[indexed].push(body);
            }
        }
    }
    let term = if control_exclusions.is_empty() {
        DiscrepancyTerm::Legacy
    } else {
        DiscrepancyTerm::LegacyWithControlExclusions
    };
    let mut field = finalize_field(&per_cell, term)?;
    for exclusion in &control_exclusions {
        tracing::info!(fold = exclusion.fold, control = %exclusion.control.as_str(), reason = ?exclusion.reason, excluded_captures = exclusion.excluded_captures, "held-out control response unassessed");
    }
    field.control_exclusions = control_exclusions;
    Ok(field)
}

fn finalize_field(per_cell: &[Vec<BodyRegion>], term: DiscrepancyTerm) -> Result<ModelErrorField> {
    let mut field = ModelErrorField::empty();
    let bins = MODEL_HUE_BINS * MODEL_S_BINS;
    let cells = bins * MODEL_C_BINS;
    let entries = MODEL_ENCODINGS * cells;
    let mut post = vec![zero_moment(); entries];
    let mut held_rms = vec![0.0_f64; entries];
    let mut bodies_count = vec![0usize; entries];
    let mut repeats = vec![0usize; entries];
    let mut evidence_cells = vec![false; entries];
    let mut classes = vec![CellClass::Unknown; entries];
    let mut bin_supported = vec![0.0_f64; MODEL_ENCODINGS * bins];
    let mut encoding_supported = [false; MODEL_ENCODINGS];
    let mut encoding_global = [0.0_f64; MODEL_ENCODINGS];
    let mut any_supported = false;
    for indexed in 0..entries {
        let bodies = &per_cell[indexed];
        if bodies.is_empty() {
            continue;
        }
        let encoding = indexed / cells;
        let cell = indexed % cells;
        let bin = cell / MODEL_C_BINS;
        bodies_count[indexed] = bodies.len();
        repeats[indexed] = bodies.iter().map(|body| body.repeats).sum();
        held_rms[indexed] = body_point(bodies).max(0.0).sqrt();
        let estimate = match term {
            DiscrepancyTerm::Legacy | DiscrepancyTerm::LegacyWithControlExclusions => {
                cell_estimate(bodies)
            }
            DiscrepancyTerm::Cohort => cohort_cell_estimate(bodies),
            DiscrepancyTerm::Transfer if bodies.len() < 2 => {
                CellClass::Local(outer_moment(bodies[0].mean))
            }
            DiscrepancyTerm::Transfer => cell_estimate(bodies),
        };
        classes[indexed] = estimate;
        match estimate {
            CellClass::Supported(moment) => {
                if matches!(term, DiscrepancyTerm::Cohort) {
                    bodies_count[indexed] = bodies.iter().filter(|body| body.repeats >= 2).count();
                    repeats[indexed] = bodies
                        .iter()
                        .filter(|body| body.repeats >= 2)
                        .map(|body| body.repeats)
                        .sum();
                }
                post[indexed] = moment;
                evidence_cells[indexed] = true;
                let radial = moment_trace(moment);
                bin_supported[encoding * bins + bin] =
                    bin_supported[encoding * bins + bin].max(radial);
                encoding_global[encoding] = encoding_global[encoding].max(radial);
                encoding_supported[encoding] = true;
                any_supported = true;
            }
            CellClass::Local(moment) => post[indexed] = moment,
            CellClass::Unknown => {}
        }
    }
    if !any_supported && matches!(term, DiscrepancyTerm::Legacy) {
        return Err(crate::types::FitError::NoModelErrorEvidence);
    }
    let global_all = encoding_global.iter().copied().fold(0.0_f64, f64::max);
    let diagnostic = model_error_diag();
    for indexed in 0..entries {
        let encoding = indexed / cells;
        let cell = indexed % cells;
        let bin = cell / MODEL_C_BINS;
        let region_supported = bin_supported[encoding * bins + bin];
        let encoding_fallback = if encoding_supported[encoding] {
            encoding_global[encoding]
        } else {
            global_all
        };
        let fallback = if region_supported > 0.0 {
            region_supported
        } else {
            encoding_fallback
        };
        match classes[indexed] {
            CellClass::Supported(_) => {}
            CellClass::Local(moment) => {
                post[indexed] = identity_moment(moment_trace(moment).max(fallback));
            }
            CellClass::Unknown => post[indexed] = identity_moment(fallback),
        }
        if diagnostic {
            let source = match classes[indexed] {
                CellClass::Supported(_) => "evidence",
                CellClass::Local(moment) if moment_trace(moment) >= fallback => "local",
                _ if region_supported > 0.0 => "region",
                _ if encoding_supported[encoding] => "encoding",
                _ => "global",
            };
            eprintln!(
                "model_error source encoding={encoding} cell={cell} source={source} radial={:.8}",
                moment_trace(post[indexed])
            );
        }
    }
    field.post = post;
    field.evidence = evidence_cells;
    field.held_out_mean_rms = held_rms;
    field.bodies = bodies_count;
    field.repeats = repeats;
    if model_error_diag()
        && let Some((indexed, moment)) = field
            .post
            .iter()
            .enumerate()
            .max_by(|left, right| moment_trace(*left.1).total_cmp(&moment_trace(*right.1)))
    {
        let encoding = indexed / cells;
        let cell = indexed % cells;
        eprintln!(
            "model_error peak encoding={encoding} cell={cell} radial={} rms={} repeats={} evidence={} class={}",
            moment_trace(*moment),
            field.held_out_mean_rms[indexed],
            field.repeats[indexed],
            field.evidence[indexed],
            match classes[indexed] {
                CellClass::Supported(_) => "supported",
                CellClass::Local(_) => "local",
                CellClass::Unknown => "unknown",
            }
        );
        for body in &per_cell[indexed] {
            eprintln!(
                "model_error cell={cell} repeats={} mean={:?} mean_covariance={:?} within={:?}",
                body.repeats, body.mean, body.mean_covariance, body.within_image,
            );
        }
    }
    Ok(field)
}

/// Add measured post-clip model moments; reliable probes also get inverse-transported pre-clip.
#[allow(clippy::too_many_arguments)]
pub fn apply_model_error(
    probes: &mut ProbeUncertainty,
    field: &ModelErrorField,
    look: &Look,
    density: &crate::types::Density,
    space: RgbSpace,
    options: &FitOptions,
    clip_k: f64,
    previous: Option<&crate::types::PreviousSupport>,
) {
    let probes_v1 = looklab_model::probes::v1();
    let mut supported = 0usize;
    let mut trace = model_error_diag().then(|| vec![(0usize, 0usize, 0.0); field.post.len()]);
    let mut bound_counts = [0usize; 2];
    let unassessed =
        !field.control_exclusions.is_empty() && !field.evidence.iter().any(|value| *value);
    for (index, probe) in probes.probes.iter_mut().enumerate() {
        let input = looklab_model::LookInput::new(probes_v1.probes[index].xyz);
        let has_evidence = field.evidence_at(&input, space);
        let prediction = look.eval(probes_v1.probes[index].xyz);
        let chain = crate::predict::clip_jacobian(prediction, space, clip_k);
        let model_post = if unassessed {
            zero_moment()
        } else {
            field.at(&input, space)
        };
        if let Some(trace) = &mut trace {
            trace[post_index(&input, space)].0 += 1;
        }
        for a in 0..3 {
            for b in 0..3 {
                probe.post_covariance[a][b] += model_post[a][b];
                probe.model_error.post[a][b] += model_post[a][b];
            }
        }
        let mut pre_clip_reliable = crate::predict::pre_clip_identified(prediction, space, clip_k);
        if pre_clip_reliable {
            if let Some(inverse) = chain.inverse() {
                let transported = transport_moment(inverse, model_post);
                if transported.iter().flatten().all(|value| value.is_finite()) {
                    let (transported, bound) = probe
                        .prior_covariance
                        .map_or((transported, false), |prior| {
                            bound_transport(inverse, model_post, transported, prior)
                        });
                    if bound {
                        pre_clip_reliable = false;
                        bound_counts[usize::from(has_evidence)] += 1;
                    }
                    for a in 0..3 {
                        for b in 0..3 {
                            probe.covariance[a][b] += transported[a][b];
                            probe.model_error.pre[a][b] += transported[a][b];
                        }
                    }
                    if let Some(trace) = &mut trace {
                        let cell = &mut trace[post_index(&input, space)];
                        cell.1 += 1;
                        cell.2 += moment_trace(transported);
                    }
                } else {
                    pre_clip_reliable = false;
                }
            } else {
                pre_clip_reliable = false;
            }
        }
        probe.sigma_de = (probe.covariance[0][0] + probe.covariance[1][1] + probe.covariance[2][2])
            .max(0.0)
            .sqrt();
        probe.post_sigma_de = (probe.post_covariance[0][0]
            + probe.post_covariance[1][1]
            + probe.post_covariance[2][2])
            .max(0.0)
            .sqrt();
        if crate::predict::partly_clipped(prediction, space, clip_k) {
            crate::uncertainty::mark_partly_clipped(probe);
        }
        probe.post_ucs =
            crate::predict::post_clip(look, probes_v1.probes[index].xyz, space, clip_k);
        if !probe
            .post_ucs
            .to_array()
            .iter()
            .all(|value| value.is_finite())
        {
            probe.post_ucs = looklab_model::output_encode_clip(prediction, space, clip_k);
        }
        probe.pre_clip_reliable = pre_clip_reliable && !probe.support_withheld;
        probe.gamut_edge = probes_v1.probes[index].id.as_str().split('-').nth(2) == Some("80");
        let complete =
            probe.calibration_covariance.is_complete() && probe.fit_covariance.is_complete();
        let previous = previous.filter(|state| {
            complete
                && state.calibration_covariance.is_complete()
                && state.fit_covariance.is_complete()
                && state.uncertainty_method == probe.uncertainty_method
        });
        let previous_sigma = previous
            .and_then(|state| state.sigma.get(index).copied())
            .unwrap_or(false);
        let previous_bias = previous
            .and_then(|state| state.bias.get(index).copied())
            .unwrap_or(false);
        let flags = crate::uncertainty::mark_support(
            probe.post_band_sigma(),
            probe.bias_de,
            probe.density,
            probe.clusters,
            density.floor,
            previous_sigma,
            previous_bias,
            options,
        );
        probe.supported_sigma = complete && flags.sigma && !probe.support_withheld;
        probe.supported_density = complete && flags.density;
        probe.supported_clusters = complete && flags.clusters;
        probe.supported_bias = complete && flags.bias;
        probe.supported_evidence = complete && has_evidence;
        probe.supported = complete && flags.all() && has_evidence && !probe.support_withheld;
        if probe.supported {
            supported += 1;
        }
    }
    if let Some(trace) = trace {
        eprintln!(
            "model_error prior bound unsupported={} evidence={}",
            bound_counts[0], bound_counts[1]
        );
        let cells = MODEL_HUE_BINS * MODEL_S_BINS * MODEL_C_BINS;
        for (indexed, (probes, reliable, contribution)) in trace.into_iter().enumerate() {
            if probes > 0 {
                eprintln!(
                    "model_error trace encoding={} cell={} probes={probes} reliable={reliable} pre={contribution:.8}",
                    indexed / cells,
                    indexed % cells
                );
            }
        }
    }
    probes.supported_fraction = supported as f64 / probes.probes.len().max(1) as f64;
}

/// Per-sample ΔE and target for an arbitrary Look over `images`.
pub fn image_errors(
    look: &Look,
    images: &[FitImage],
    options: &FitOptions,
) -> Result<Vec<(f64, Ucs)>> {
    let problem = Problem::new_with(images, None, options)?;
    let mut out = Vec::with_capacity(problem.samples.len());
    for sample in &problem.samples {
        let index = sample.image as usize;
        let image = &images[index];
        let scale = libm::pow(2.0, image.exposure_hint);
        let xyz = looklab_color::Xyz::from_array(image.transform.mul_vec([
            sample.rgb[0] * scale,
            sample.rgb[1] * scale,
            sample.rgb[2] * scale,
        ]));
        out.push((
            delta_e_ucs(look.eval(xyz), sample.target.ucs),
            sample.target.ucs,
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::types::{Density, ProbeEstimate, ProbeUncertainty};

    fn density() -> Density {
        Density {
            s_bins: 36,
            hue_bins: 24,
            c_bins: 12,
            counts: vec![1.0; 36 * 24 * 12],
            total: 1.0,
            floor: 0.0,
        }
    }

    fn probes() -> ProbeUncertainty {
        let ids = looklab_model::probes::v1();
        let probes = ids
            .probes
            .iter()
            .enumerate()
            .map(|(index, _)| ProbeEstimate {
                uncertainty_method: Default::default(),
                calibration_covariance: Default::default(),
                fit_covariance: Default::default(),
                band_factor: Default::default(),
                sampling_covariance: Default::default(),
                post_covariance_state: Default::default(),
                id_hint: index,
                ucs: looklab_color::ucs::Ucs::new(50.0, 0.0, 0.0),
                covariance: [[0.0; 3]; 3],
                prior_covariance: None,
                sigma_de: 0.0,
                post_ucs: looklab_color::ucs::Ucs::new(50.0, 0.0, 0.0),
                post_covariance: [[0.0; 3]; 3],
                model_error: Default::default(),
                post_sigma_de: 0.0,
                bias_de: 0.0,
                pre_clip_reliable: true,
                gamut_edge: false,
                density: 1.0,
                supported_sigma: false,
                supported_density: false,
                supported_clusters: false,
                supported_bias: false,
                supported_evidence: false,
                supported: false,
                support_withheld: false,
                clusters: 5,
            })
            .collect();
        ProbeUncertainty {
            exposure_origin_sd: None,
            probes,
            ids: ids.probes.iter().map(|probe| probe.id.clone()).collect(),
            supported_fraction: 0.0,
        }
    }

    #[test]
    fn amplified_discrepancy_is_bounded_by_prior_plus_unit_transport() {
        let prior = [[4.0, 1.0, 0.0], [1.0, 2.0, 0.0], [0.0, 0.0, 0.5]];
        let post = [[4.0, -1.0, 0.0], [-1.0, 1.0, 0.1], [0.0, 0.1, 0.2]];
        let inverse = Mat3::diag([3.0, 1.0, 0.5]);
        let amplified = [[36.0, -3.0, 0.0], [-3.0, 1.0, 0.05], [0.0, 0.05, 0.05]];
        let unit = [[4.0, -1.0, 0.0], [-1.0, 1.0, 0.05], [0.0, 0.05, 0.05]];
        let (bounded, binds) = bound_transport(inverse, post, amplified, prior);
        assert!(binds);
        let (difference_eigenvalues, _) =
            symmetric_eigen(moment_sub(moment_add(prior, unit), bounded));
        assert!(difference_eigenvalues.iter().all(|&value| value >= -1e-10));
        let (bounded_eigenvalues, _) = symmetric_eigen(bounded);
        assert!(bounded_eigenvalues.iter().all(|&value| value >= -1e-10));
        assert!(moment_trace(bounded) > 2.0);
    }

    #[test]
    fn unit_amplification_is_bit_identical_even_above_prior() {
        let prior = identity_moment(0.1);
        let post = [[4.0, 1.0, 0.0], [1.0, 2.0, -0.0], [0.0, -0.0, 0.5]];
        let transported = [[4.0, 0.5, 0.0], [0.5, 0.5, -0.0], [0.0, -0.0, 0.5]];
        let (bounded, binds) =
            bound_transport(Mat3::diag([1.0, 0.5, 1.0]), post, transported, prior);
        assert!(!binds);
        assert_eq!(
            bounded.map(|row| row.map(f64::to_bits)),
            transported.map(|row| row.map(f64::to_bits))
        );
    }

    #[test]
    fn subprior_discrepancy_is_bit_identical() {
        let prior = [[4.0, 1.0, 0.0], [1.0, 2.0, 0.0], [0.0, 0.0, 0.5]];
        let below = [[2.0, 0.25, 0.0], [0.25, 1.0, -0.0], [0.0, -0.0, 0.25]];
        let (bounded, binds) = bound_discrepancy(below, prior);
        assert!(!binds);
        assert_eq!(
            bounded.map(|row| row.map(f64::to_bits)),
            below.map(|row| row.map(f64::to_bits))
        );
    }

    #[test]
    fn prior_bound_changes_only_pre_clip_identification_and_covariance() {
        let look = Look::colorimetric_spline().expect("look");
        let mut field = ModelErrorField::empty();
        field.post.fill(identity_moment(1.0));
        field.evidence.fill(true);
        let mut control = probes();
        let options = FitOptions::default();
        let apply = |estimates: &mut ProbeUncertainty| {
            apply_model_error(
                estimates,
                &field,
                &look,
                &density(),
                RgbSpace::Srgb,
                &options,
                0.03,
                None,
            );
        };
        apply(&mut control);
        let index = control
            .probes
            .iter()
            .position(|probe| probe.pre_clip_reliable && probe.sigma_de * probe.sigma_de > 3.01)
            .expect("reliable probe");
        let mut high_prior = probes();
        high_prior.probes[index].prior_covariance = Some(identity_moment(1e12));
        apply(&mut high_prior);
        assert_eq!(
            high_prior.probes[index].covariance,
            control.probes[index].covariance
        );
        assert!(high_prior.probes[index].pre_clip_reliable);
        let mut low_prior = probes();
        low_prior.probes[index].prior_covariance = Some(identity_moment(1e-8));
        apply(&mut low_prior);
        let bounded = &low_prior.probes[index];
        let uncapped = &control.probes[index];
        assert!(!bounded.pre_clip_reliable);
        assert!(bounded.sigma_de < uncapped.sigma_de);
        assert_eq!(bounded.post_covariance, uncapped.post_covariance);
        assert_eq!(bounded.supported, uncapped.supported);
        assert_eq!(bounded.supported_evidence, uncapped.supported_evidence);
    }

    #[test]
    fn directional_post_moment_is_not_divided_or_clipped_twice() {
        let look = Look::colorimetric_spline().expect("look");
        let mut field = ModelErrorField::empty();
        let moment = [[4.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]];
        field.post.fill(moment);
        let mut estimates = probes();
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions {
                density_floor: 0.0,
                ..FitOptions::default()
            },
            0.03,
            None,
        );
        let post = estimates.probes[0].post_covariance;
        assert!(post[0][0] >= 4.0 - 1e-12);
        assert!(estimates.probes[0].post_sigma_de >= 2.0 - 1e-12);
    }

    /// The stated covariance minus the recorded moment is the covariance from before
    /// `apply_model_error`, pre-clip and post-clip, so consumers can separate the two layers.
    #[test]
    fn the_recorded_moment_separates_from_the_covariance_it_was_added_to() {
        let look = Look::colorimetric_spline().expect("look");
        let mut field = ModelErrorField::empty();
        field
            .post
            .fill([[1.0, 0.25, 0.0], [0.25, 0.5, 0.0], [0.0, 0.0, 0.75]]);
        field.evidence.fill(true);
        let mut estimates = probes();
        for probe in &mut estimates.probes {
            probe.covariance = identity_moment(0.5);
            probe.post_covariance = identity_moment(0.25);
        }
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions::default(),
            0.03,
            None,
        );
        let close = |left: [[f64; 3]; 3], right: [[f64; 3]; 3]| {
            left.iter()
                .flatten()
                .zip(right.iter().flatten())
                .all(|(a, b)| (a - b).abs() <= 1e-12)
        };
        let mut transported = 0;
        for probe in &estimates.probes {
            assert!(close(
                moment_sub(probe.covariance, probe.model_error.pre),
                identity_moment(0.5)
            ));
            if probe.post_covariance_state == looklab_model::file::PostCovarianceState::Estimated {
                assert!(close(
                    moment_sub(probe.post_covariance, probe.model_error.post),
                    identity_moment(0.25)
                ));
                assert!(moment_trace(probe.model_error.post) > 2.0);
            } else {
                assert_eq!(probe.model_error.post, [[0.0; 3]; 3]);
            }
            transported += usize::from(moment_trace(probe.model_error.pre) > 0.0);
        }
        assert!(transported > 0, "some probes carry a pre-clip moment");
    }

    #[test]
    fn partly_clipped_publication_withholds_post_covariance() {
        let mut look = Look::colorimetric_spline().expect("look");
        look.color.g.plane.fill(0.5);
        look.color.g.volume.fill(0.5);
        let mut field = ModelErrorField::empty();
        let moment = [[0.04, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]];
        field.post.fill(moment);
        let mut estimates = probes();
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions::default(),
            0.03,
            None,
        );
        let mut partly = 0;
        for (probe, input) in estimates
            .probes
            .iter()
            .zip(looklab_model::probes::v1().probes)
        {
            if crate::predict::partly_clipped(look.eval(input.xyz), RgbSpace::Srgb, 0.03) {
                partly += 1;
                assert_eq!(
                    probe.post_covariance_state,
                    looklab_model::file::PostCovarianceState::PartlyClipped
                );
                assert_eq!(
                    probe.post_covariance,
                    crate::uncertainty::UNKNOWN_POST_COVARIANCE
                );
                assert!(!probe.supported);
            } else {
                assert_eq!(probe.post_covariance, moment);
            }
        }
        assert!(partly > 0);
    }

    #[test]
    fn pre_clip_transport_only_for_reliable_probes() {
        let mut look = Look::colorimetric_spline().expect("look");
        look.color.g.plane.fill(0.5);
        look.color.g.volume.fill(0.5);
        let mut field = ModelErrorField::empty();
        let moment = [[4.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]];
        field.post.fill(moment);
        let mut estimates = probes();
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions {
                density_floor: 0.0,
                ..FitOptions::default()
            },
            0.03,
            None,
        );
        let mut reliable = false;
        let mut unreliable = false;
        for probe in &estimates.probes {
            let pre = moment_trace(probe.covariance);
            let post = moment_trace(probe.post_covariance);
            if probe.pre_clip_reliable {
                reliable = true;
                assert!(pre > 1e-12, "reliable probe got no pre-clip model term");
            } else {
                unreliable = true;
                assert!(pre < 1e-12, "unreliable probe invented a pre-clip term");
            }
            assert!(post >= 4.0 - 1e-12, "post model moment missing");
        }
        assert!(reliable, "fixture has no reliable probe");
        assert!(unreliable, "fixture has no unreliable probe");
    }

    #[test]
    fn withheld_probes_stay_unsupported_after_model_error() {
        const MID_GRAY: usize = 30;
        let look = Look::colorimetric_spline().expect("look");
        let mut field = ModelErrorField::empty();
        let moment = [[0.25, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]];
        field.post.fill(moment);
        field.evidence.fill(true);
        let mut estimates = probes();
        estimates.probes[MID_GRAY].support_withheld = true;
        estimates.probes[MID_GRAY].pre_clip_reliable = false;
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions {
                density_floor: 0.0,
                ..FitOptions::default()
            },
            0.03,
            None,
        );
        crate::uncertainty::unsupport_unreliable(&mut estimates);
        let withheld = &estimates.probes[MID_GRAY];
        assert!(withheld.support_withheld);
        assert!(!withheld.supported);
        assert!(!withheld.supported_sigma);
        assert!(!withheld.pre_clip_reliable);
        assert!(
            estimates.probes[1..].iter().any(|probe| probe.supported),
            "full evidence made no probe supported"
        );
        let mut control = probes();
        apply_model_error(
            &mut control,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions {
                density_floor: 0.0,
                ..FitOptions::default()
            },
            0.03,
            None,
        );
        crate::uncertainty::unsupport_unreliable(&mut control);
        assert!(
            control.probes[MID_GRAY].supported,
            "a mid-gray probe fails support without the withheld bit"
        );
    }

    #[test]
    fn missing_held_out_evidence_unsupports_its_cell() {
        let look = Look::colorimetric_spline().expect("look");
        let options = FitOptions {
            density_floor: 0.0,
            ..FitOptions::default()
        };
        let mut field = ModelErrorField::empty();
        field.evidence.fill(true);
        let probe_set = looklab_model::probes::v1();
        let input = LookInput::new(probe_set.probes[0].xyz);
        let cell = post_index(&input, RgbSpace::Srgb);
        field.evidence[cell] = false;

        let mut estimates = probes();
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &options,
            0.03,
            None,
        );
        let probe = &estimates.probes[0];
        assert!(!probe.supported_evidence);
        assert!(!probe.supported, "a cell without evidence is supported");
        assert!(
            probe.supported_sigma
                && probe.supported_density
                && probe.supported_clusters
                && probe.supported_bias,
            "the other causes should still pass"
        );

        field.evidence.fill(true);
        let mut control = probes();
        apply_model_error(
            &mut control,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &options,
            0.03,
            None,
        );
        assert!(control.probes[0].supported_evidence);
        assert!(
            control.probes[0].supported,
            "the same probe is supported once the cell has evidence"
        );
    }

    #[test]
    fn unassessed_control_field_does_not_add_discrepancy_covariance() {
        let mut field = ModelErrorField::empty();
        field.post.fill(identity_moment(10.0));
        field.control_exclusions.push(FoldControlExclusion {
            fold: 0,
            control: ControlKey::new("color_chrome_fx_blue").expect("control"),
            reason: FoldControlExclusionReason::NoReferenceCapture,
            excluded_captures: 2,
        });
        let mut estimates = probes();
        for probe in &mut estimates.probes {
            probe.covariance = identity_moment(0.1);
            probe.post_covariance = identity_moment(0.2);
            probe.supported_evidence = true;
            probe.supported = true;
        }
        estimates.supported_fraction = 1.0;
        let look = Look::colorimetric_spline().expect("look");
        let mut baseline = estimates.clone();
        apply_model_error(
            &mut baseline,
            &ModelErrorField::empty(),
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions::default(),
            0.03,
            None,
        );
        apply_model_error(
            &mut estimates,
            &field,
            &look,
            &density(),
            RgbSpace::Srgb,
            &FitOptions::default(),
            0.03,
            None,
        );
        assert_eq!(estimates.supported_fraction, 0.0);
        for (probe, baseline) in estimates.probes.iter().zip(&baseline.probes) {
            assert!(!probe.supported_evidence);
            assert!(!probe.supported);
            assert_eq!(probe.covariance, baseline.covariance);
            assert_eq!(probe.post_covariance, baseline.post_covariance);
        }
    }

    #[test]
    fn large_body_variance_keeps_mean_uncertainty() {
        let body = |mean: f64| BodyRegion {
            mean: [mean, 0.0, 0.0],
            mean_covariance: Some(identity_moment(100.0)),
            within_image: None,
            repeats: 2,
        };
        let CellClass::Supported(moment) = cell_estimate(&[body(1.0), body(-1.0)]) else {
            panic!("two independent bodies are supported");
        };
        assert!(
            moment_trace(moment) > 1.0,
            "large body variance erased mean uncertainty"
        );
    }

    #[test]
    fn repeated_member_captures_support_cells_without_transfer_inflation() {
        let mut cells = vec![Vec::new(); ModelErrorField::empty().post.len()];
        let probe = &looklab_model::probes::v1().probes[0];
        let input = LookInput::new(probe.xyz);
        let index = post_index(&input, RgbSpace::Srgb);
        for residual in [-0.4, 0.4] {
            let capture = ImageRegion {
                mean: [residual, 0.0, 0.0],
                within: None,
            };
            cells[index].push(BodyRegion::from_units(&[capture; 2]).unwrap());
        }
        let cohort = finalize_field(&cells, DiscrepancyTerm::Cohort).unwrap();
        let transfer = finalize_field(&cells, DiscrepancyTerm::Transfer).unwrap();
        assert!((cohort.radial(&input, RgbSpace::Srgb) - 0.16).abs() < 1e-12);
        assert!(transfer.radial(&input, RgbSpace::Srgb) > 2.25);
        let look = Look::colorimetric_spline().unwrap();
        let options = FitOptions::default();
        let mut supported = probes();
        let mut denied = probes();
        for (estimates, field) in [(&mut supported, &cohort), (&mut denied, &transfer)] {
            apply_model_error(
                estimates,
                field,
                &look,
                &density(),
                RgbSpace::Srgb,
                &options,
                0.03,
                None,
            );
        }
        assert!(supported.probes[0].supported);
        assert!(!denied.probes[0].supported_sigma);
    }

    #[test]
    fn singleton_captures_never_create_cohort_support() {
        let mut cells = vec![Vec::new(); ModelErrorField::empty().post.len()];
        let capture = ImageRegion {
            mean: [0.4, 0.0, 0.0],
            within: Some(identity_moment(0.001)),
        };
        cells[0] = vec![BodyRegion::from_units(&[capture]).unwrap(); 2];
        let cohort = finalize_field(&cells, DiscrepancyTerm::Cohort).unwrap();
        let transfer = finalize_field(&cells, DiscrepancyTerm::Transfer).unwrap();
        assert!(!cohort.evidence[0]);
        assert!((cohort.held_out_mean_rms[0] - 0.4).abs() < 1e-12);
        assert!(transfer.evidence[0]);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn cohort_records_reserved_capture_evidence_by_body() {
        let mut data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 300,
            exposure_sd: 0.0,
            wb_sd: 0.0,
            hint_sd: 0.0,
            ..crate::synth::SynthConfig::default()
        });
        for (index, image) in data.images.iter_mut().enumerate() {
            image.holdout_group = Some(crate::HoldoutGroupId::new([7; 32]));
            image.capture_id = Some(crate::CaptureId::Image([index as u8 + 1; 16]));
        }
        let rows = |images: &[FitImage]| {
            images
                .iter()
                .map(|image| crate::problem::RowModel {
                    group: 0,
                    model: None,
                    clip_k: data.clip_k,
                    firmware: [0.0; 2],
                    eligible_transform: image.transform,
                    eligible_hint: image.exposure_hint,
                })
                .collect::<Vec<_>>()
        };
        let body = looklab_schema::BodyId::new("fujifilm/x-t5").unwrap();
        let absent = looklab_schema::BodyId::new("fujifilm/x-t4").unwrap();
        let options = FitOptions::default();
        let measure = |images: &[FitImage], indices: &[usize]| {
            let rows = rows(images);
            let mut accumulator = DiscrepancyAccumulator::cohort();
            accumulator
                .score(
                    &body,
                    images,
                    &rows,
                    indices,
                    1,
                    &data.truth,
                    &options,
                    data.clip_k,
                    &[],
                )
                .unwrap();
            accumulator
                .score(
                    &absent,
                    images,
                    &rows,
                    &[],
                    0,
                    &data.truth,
                    &options,
                    data.clip_k,
                    &[],
                )
                .unwrap();
            accumulator.finish().unwrap()
        };
        let single = measure(&data.images, &[0]);
        assert_eq!(
            single.bodies[0].unsupported,
            Some(UnsupportedHoldout::OneHeldOutCapture)
        );
        assert_eq!(single.bodies[0].captures, 1);
        assert!(single.bodies[0].single_capture_cells > 0);
        assert!(single.bodies[0].singleton_points.iter().any(|point| {
            point.residual_mean.iter().any(|&value| value != 0.0)
                && !single.field.evidence[point.post_index]
        }));
        assert!(single.field.held_out_mean_rms.iter().any(|&rms| rms > 0.0));
        assert!(!single.field.evidence.iter().any(|&supported| supported));
        let repeated = measure(&data.images, &[0, 1]);
        assert_eq!(repeated.bodies[0].unsupported, None);
        assert_eq!(repeated.bodies[0].captures, 2);
        assert!(repeated.field.evidence.iter().any(|&supported| supported));
        assert_eq!(
            repeated.bodies[1].unsupported,
            Some(UnsupportedHoldout::NoReservedUnit)
        );
        assert_eq!(repeated.bodies[1].captures, 0);
        let copies = [data.images[0].clone(), data.images[0].clone()];
        let same_capture = measure(&copies, &[0, 1]);
        assert_eq!(same_capture.bodies[0].captures, 1);
        assert_eq!(
            same_capture.bodies[0].unsupported,
            Some(UnsupportedHoldout::OneHeldOutCapture)
        );
        assert!(
            !same_capture
                .field
                .evidence
                .iter()
                .any(|&supported| supported)
        );
    }

    #[cfg(feature = "synth")]
    #[test]
    fn held_out_realization_predicts_with_response_and_firmware() {
        use looklab_model::realization::{Affect, LayerKind};
        let mut images = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 24,
            ..crate::synth::SynthConfig::default()
        })
        .images;
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .expect("body schema");
        let sim = looklab_schema::SimKey::new("classic_chrome").unwrap();
        let mut model = ControlResponseModel::zeroed(&schema, 1, &sim, 1).unwrap();
        let index = model
            .controls
            .iter()
            .position(|control| !control.values.is_empty())
            .unwrap();
        model.controls = vec![model.controls.swap_remove(index)];
        model.exposure.modes.clear();
        model.exposure.steps.clear();
        model.wb.controls.clear();
        let control = &mut model.controls[0];
        control.affects = vec![Affect::Tone];
        control.values.truncate(1);
        control.values[0].delta.add(LayerKind::Tone, 0, 0.15);
        images[1]
            .settings
            .set(control.key.clone(), control.values[0].value.clone());
        let rows = [
            crate::problem::RowModel {
                group: 0,
                model: None,
                clip_k: 0.03,
                firmware: [0.0; 2],
                eligible_transform: images[0].transform,
                eligible_hint: images[0].exposure_hint,
            },
            crate::problem::RowModel {
                group: 1,
                model: Some(&model),
                clip_k: 0.04,
                firmware: [0.2, 0.1],
                eligible_transform: images[1].transform,
                eligible_hint: images[1].exposure_hint,
            },
        ];
        let (held, held_rows) = fold_images(&images, &[1], Some(&rows));
        let held_rows = held_rows.unwrap();
        let problem = Problem::new_with_rows(&held, &held_rows, &FitOptions::default()).unwrap();
        let look = Look::colorimetric_spline().unwrap();
        let mut params = crate::fit::params_from_look(&problem, &look);
        crate::fit::seed_row_responses(&problem, &mut params, &held_rows);
        let realized = problem.realized_look(&params, 0).unwrap();
        let (delta, _) = model.delta(&images[1].settings);
        let firmware_only = crate::hierarchical::firmware_look(&params.look(), rows[1].firmware);
        let expected = delta.apply(&firmware_only).unwrap();
        let input = looklab_color::Xyz::from_array([0.2, 0.3, 0.4]);
        let error = delta_e_ucs(realized.eval(input), expected.eval(input));
        assert!(error < 1e-9, "held-out prediction differs by {error}");
        assert!(delta_e_ucs(realized.eval(input), firmware_only.eval(input)) > 0.05);
        assert!(delta_e_ucs(firmware_only.eval(input), params.look().eval(input)) > 0.05);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn separately_prepared_uploads_are_held_out_in_the_same_fold() {
        let mut images = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 3,
            samples_per_image: 24,
            ..crate::synth::SynthConfig::default()
        })
        .images;
        let unit = crate::HoldoutGroupId::new([1; 32]);
        images[0].holdout_group = Some(unit);
        images[2].holdout_group = Some(unit);
        images[1].holdout_group = Some(crate::HoldoutGroupId::new([2; 32]));
        let folds = image_folds(&images);
        assert_eq!(folds.len(), 2);
        assert!(
            folds
                .iter()
                .any(|held| held.contains(&0) && held.contains(&2) && !held.contains(&1))
        );
        images[1].holdout_group = Some(unit);
        assert!(image_folds(&images).is_empty());
    }

    #[cfg(feature = "synth")]
    #[test]
    fn single_body_pools_use_image_folds() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 4,
            samples_per_image: 200,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            max_samples_per_image: 200,
            hessian_samples: 500,
            max_sweeps: 64,
            sweep_budget: 2_000_000.0,
            ..FitOptions::default()
        };
        let field =
            estimate_model_error(&data.images, &[], None, &options, 0.03).expect("image folds");
        assert!(field.held_out_mean_rms.iter().any(|value| *value > 0.0));
    }

    #[cfg(feature = "synth")]
    #[test]
    fn a_failed_fold_is_not_reported_as_no_evidence() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 4,
            samples_per_image: 200,
            ..crate::synth::SynthConfig::default()
        });
        let mut images = data.images;
        for image in &mut images {
            image.transform = looklab_color::linalg::Mat3([[f64::NAN; 3]; 3]);
        }
        let options = FitOptions {
            max_samples_per_image: 200,
            hessian_samples: 500,
            max_sweeps: 64,
            sweep_budget: 2_000_000.0,
            ..FitOptions::default()
        };
        assert!(matches!(
            estimate_model_error(&images, &[], None, &options, 0.03),
            Err(crate::types::FitError::ModelErrorFailed)
        ));
    }

    #[cfg(feature = "synth")]
    #[test]
    fn an_unconverged_refit_is_not_a_hard_failure() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 4,
            samples_per_image: 200,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            max_samples_per_image: 200,
            hessian_samples: 500,
            max_sweeps: 1,
            sweep_budget: 2_000_000.0,
            ..FitOptions::default()
        };
        assert!(matches!(
            estimate_model_error(&data.images, &[], None, &options, 0.03),
            Err(crate::types::FitError::HeldOutRefitNotConverged)
        ));
    }
}
