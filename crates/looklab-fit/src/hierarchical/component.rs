// SPDX-License-Identifier: AGPL-3.0-or-later
//! Component joint refinement of the hierarchical fit (docs/02 §4.3).
//!
//! The joint set is every free family Look coefficient, the per-family firmware
//! offsets, the per-body border `(Δ, ξ, ω)` and the per-realization `(clip, D)`.
//! Per-image nuisances are eliminated by the shared reduced solve. The objective
//! is the native-stage penalized Student-t likelihood of §4.1 with the §3.9
//! domain penalty, the frozen Look smoothness at the Look solve's `λ`, the body
//! and realization priors, the chart-anchor term and, in an unanchored component,
//! the soft mean-zero `Δ` gauge prior.

use std::rc::Rc;
use std::sync::Arc;

use looklab_body::Delta6;
use looklab_model::Look;
use looklab_model::basis::{RESIDUAL_COEFS, S_COEFS, TONE_COEFS, VOLUME_COEFS};
use looklab_model::domain_penalty::DOMAIN_AXES;
use looklab_model::realization::Delta;
use looklab_schema::LookId;

use crate::fit::{
    self, JointGroup, JointModel, JointModelParts, JointRow, JointRowAccumulator, JointRowPenalty,
    SolveFailure, look_penalty_entries, residual_prior_entries, response_penalty_entries,
};
use crate::layout::Layout;
use crate::predict::{ColumnMap, ImageCtx, Jac, ToneClamp, evaluate_sample};
use crate::problem::Problem;
use crate::row_cache::{DERIVATIVE_CACHE_BYTES, DerivativeBudget, RowCache};
use crate::types::{FitStage, ImageIntent, StageLambdas};

mod cached_row;
mod row_groups;
mod row_source;

use super::{
    BodyData, BodyState, ComponentGauge, ExposureModeId, FamilyFirmwareId, FirmwareId, HierImage,
    HierInput, HierOptions, RealizationState, WbModeClass, contributor_index, firmware_look,
    tone_slopes,
};

struct FamilyBlock {
    id: LookId,
    layout: Layout,
    /// Local Look indices in joint order: layer blocks, then free residual coordinates.
    look_coords: Vec<usize>,
    /// Local Look index to joint index; `u32::MAX` when pinned.
    look_joint: Vec<u32>,
    start: usize,
    lambdas: StageLambdas,
    residual_free: Vec<bool>,
    firmware: Vec<(FirmwareId, [usize; 2])>,
    firmware_prior_sd: [f64; 2],
}

struct BodyBlock {
    delta: [usize; 6],
    xi: Vec<(ExposureModeId, usize)>,
    omega: Vec<(WbModeClass, [usize; 2])>,
    active_images: usize,
}

struct RealizationBlock {
    body: usize,
    family: usize,
    state_index: usize,
    problem: Problem,
    /// Recipe-only rows, evaluated for feasibility and never for cost.
    recipe: Option<Problem>,
    recipe_tags: Vec<HierImage>,
    recipe_nuisances: Vec<[f64; 3]>,
    /// Active native images, parallel to `problem.images`.
    tags: Vec<HierImage>,
    active: Vec<usize>,
    clip: usize,
    response: Vec<usize>,
    image: Vec<[usize; 3]>,
    /// Global image slot of each active image in the reduced solve.
    image_slot: Vec<usize>,
    /// Response smoothness entries in local response coordinates.
    response_penalty: Vec<(usize, usize, f64)>,
}

struct GaugePrior {
    delta: Vec<[usize; 6]>,
    /// `n_c / N`.
    weights: Vec<f64>,
    precision: f64,
}

impl GaugePrior {
    /// Value, gradient and curvature of `½ κ ‖Σ_c w_c Δ_c‖²`.
    #[allow(clippy::type_complexity)]
    fn terms(&self, theta: &[f64]) -> (f64, Vec<(usize, f64)>, Vec<(usize, usize, f64)>) {
        let mut mean = [0.0_f64; 6];
        for (body, weight) in self.delta.iter().zip(&self.weights) {
            for (slot, joint) in body.iter().enumerate() {
                mean[slot] += weight * theta[*joint];
            }
        }
        let value = 0.5 * self.precision * mean.iter().map(|entry| entry * entry).sum::<f64>();
        let mut gradient = Vec::new();
        for (body, weight) in self.delta.iter().zip(&self.weights) {
            for (slot, joint) in body.iter().enumerate() {
                gradient.push((*joint, self.precision * weight * mean[slot]));
            }
        }
        let mut curvature = Vec::new();
        for (left, weight_left) in self.delta.iter().zip(&self.weights) {
            for (right, weight_right) in self.delta.iter().zip(&self.weights) {
                let entry = self.precision * weight_left * weight_right;
                for slot in 0..6 {
                    curvature.push((left[slot], right[slot], entry));
                }
            }
        }
        (value, gradient, curvature)
    }
}

/// Immutable component definition shared by the mutable problem and every frozen
/// row source derived from it.
pub(super) struct ComponentDefinition {
    families: Vec<FamilyBlock>,
    bodies: Vec<BodyBlock>,
    /// Input body index of each component body.
    body_index: Vec<usize>,
    body_data: Vec<BodyData>,
    realizations: Vec<RealizationBlock>,
    gauge: Option<GaugePrior>,
    contributors: Vec<super::ContributorId>,
    options: HierOptions,
    outer_count: usize,
    image_start: usize,
    dim: usize,
    /// Disjoint namespace for body and image columns handed to `evaluate_sample`.
    column_offset: usize,
    raw_len: usize,
    /// Joint coordinates the recipe rows read; every other coordinate is an image nuisance.
    recipe_slots: Vec<usize>,
}

pub(super) struct ComponentProblem {
    definition: Arc<ComponentDefinition>,
    sigma: Vec<f64>,
    theta: Vec<f64>,
    /// Set when the last sweep found every recipe row feasible at its `theta`.
    recipe_checked: std::cell::Cell<bool>,
    cache_budget: std::sync::LazyLock<Arc<DerivativeBudget>>,
}

impl std::ops::Deref for ComponentProblem {
    type Target = ComponentDefinition;

    fn deref(&self) -> &ComponentDefinition {
        &self.definition
    }
}

pub(super) struct RowCurvature {
    pub(super) curvature: crate::predict::SampleCurvature,
    pub(super) raw_to_joint: Vec<(u32, u32)>,
    pub(super) firmware_raw: Vec<(u32, u32)>,
}

/// `(joint column, ∂p/∂θ, Jᵀr, ∂axis/∂θ)` of one retained column.
type Mapped = (u32, [f64; 3], f64, [f64; DOMAIN_AXES]);

/// `weight · P_gn` of one sample.
type PenaltyGn = [[f64; DOMAIN_AXES]; DOMAIN_AXES];

/// Owned summary of one canonical native sample. The visit passes the borrowed
/// mapped-column scratch and penalty Gauss-Newton matrix alongside it.
struct NativeRow {
    image: u32,
    /// Student-t contribution `w·α`; the retained row's weight.
    weight: f64,
    /// `−2(ν+3)/q²` times the sample weight.
    robust: f64,
    /// Native sample weight before the Student-t contribution.
    sample_weight: f64,
    squared: f64,
    contributor: usize,
    variance: f64,
    penalty_value: f64,
    penalty_gradient: [f64; DOMAIN_AXES],
    curvature: Option<RowCurvature>,
}

/// Builds the owned retained row from one borrowed evaluation.
fn retained_row(
    mapped: &[Mapped],
    image: u32,
    weight: f64,
    robust: f64,
    penalty_gn: &PenaltyGn,
) -> JointRow {
    let gn_present = penalty_gn.iter().flatten().any(|value| *value != 0.0);
    let penalty = gn_present.then(|| {
        let mut values = Vec::with_capacity(mapped.len() * DOMAIN_AXES + JointRowPenalty::MATRIX);
        for (_, _, _, axis) in mapped {
            values.extend_from_slice(axis);
        }
        for row in penalty_gn {
            values.extend_from_slice(row);
        }
        JointRowPenalty::from_flat(values, false, true)
    });
    JointRow {
        columns: mapped
            .iter()
            .map(|(joint, derivative, _, _)| (*joint, *derivative))
            .collect(),
        image: Some(image),
        residual_columns: Vec::new(),
        weight,
        robust_terms: mapped.iter().map(|(_, _, term, _)| *term).collect(),
        robust,
        penalty,
        second: None,
    }
}

impl NativeRow {
    /// Owned row plus its optional curvature payload.
    fn into_row(
        self,
        mapped: &[Mapped],
        penalty_gn: &PenaltyGn,
    ) -> (JointRow, Option<RowCurvature>) {
        (
            retained_row(mapped, self.image, self.weight, self.robust, penalty_gn),
            self.curvature,
        )
    }

    fn into_evaluated(self, mapped: &[Mapped], penalty_gn: &PenaltyGn) -> EvaluatedRow {
        EvaluatedRow {
            row: retained_row(mapped, self.image, self.weight, self.robust, penalty_gn),
            curvature: self.curvature,
        }
    }
}

/// One canonical native sample evaluated at a frozen state.
///
/// Owned adapter for the streaming operator path; the sweep consumes the
/// borrowed evaluation directly and only builds this row when rows are wanted.
pub(super) struct EvaluatedRow {
    pub(super) row: JointRow,
    /// Prediction and penalty second-order payload; present when the visit asked
    /// for curvature.
    pub(super) curvature: Option<RowCurvature>,
}

/// Frozen row source: the immutable definition plus the `theta`/`sigma` it was
/// frozen at. The source never reads the mutable problem's state, so trial or
/// accepted-state mutation cannot change an existing operator.
pub(super) struct FrozenRows {
    definition: Arc<ComponentDefinition>,
    theta: Vec<f64>,
    sigma: Vec<f64>,
}

impl FrozenRows {
    /// Number of native samples; recipe feasibility rows are excluded.
    pub(super) fn sample_count(&self) -> usize {
        self.definition
            .realizations
            .iter()
            .map(|block| block.problem.samples.len())
            .sum()
    }

    /// Width of the raw per-sample derivative buffer.
    pub(super) fn raw_len(&self) -> usize {
        self.definition.raw_len
    }

    /// Regenerates a canonical suffix and stops at the first callback failure.
    pub(super) fn try_visit_from(
        &self,
        start: usize,
        curvature: bool,
        visitor: &mut dyn FnMut(EvaluatedRow) -> Option<()>,
    ) -> Option<()> {
        self.definition.visit_native(
            &self.theta,
            &self.sigma,
            start,
            curvature,
            &mut |mapped, penalty_gn, row| visitor(row.into_evaluated(mapped, penalty_gn)),
        )
    }
}

impl ComponentDefinition {
    /// Core native evaluator: borrows the definition and the `theta`/`sigma`
    /// arrays, reuses one mapped-column scratch buffer, and hands each evaluated
    /// sample to `visitor` without retaining a row. Rows before `start` are
    /// skipped without regeneration; whole realizations that precede `start` are
    /// skipped before any look or image context is built.
    fn visit_native<F>(
        &self,
        theta: &[f64],
        sigma: &[f64],
        start: usize,
        curvature: bool,
        visitor: &mut F,
    ) -> Option<()>
    where
        F: FnMut(&[Mapped], &PenaltyGn, NativeRow) -> Option<()>,
    {
        let mut base = 0usize;
        for block in &self.realizations {
            let count = block.problem.samples.len();
            let local_start = start.saturating_sub(base);
            if local_start >= count {
                // Every native row of this realization precedes `start`.
                base += count;
                continue;
            }
            let family = &self.families[block.family];
            let coefficients = response_coefficients(block, theta);
            let delta = Delta6::new(core::array::from_fn(|index| {
                theta[self.bodies[block.body].delta[index]]
            }))
            .ok()?;
            let body = &self.bodies[block.body];
            let builder =
                ActiveLookBuilder::new(family, theta, &block.problem, &block.tags, &coefficients);
            let mut jac = Jac::default();
            let mut mapped: Vec<Mapped> = Vec::new();
            // The canonical samples are contiguous per image, but `start` may resume
            // inside a realization and a return to an earlier image regenerates it.
            let mut active_position = block.problem.samples[local_start].image as usize;
            let mut current = builder.build(active_position);
            for sample in &block.problem.samples[local_start..] {
                let position = sample.image as usize;
                if position != active_position {
                    // Drop the previous image's template before evaluating the next.
                    drop(current);
                    current = builder.build(position);
                    active_position = position;
                }
                let tag = &block.tags[position];
                let nuisance = [
                    theta[block.image[position][0]],
                    theta[block.image[position][1]],
                    theta[block.image[position][2]],
                ];
                let xi = body
                    .xi
                    .iter()
                    .find(|(mode, _)| *mode == tag.image.exposure_mode)
                    .map_or(0.0, |(_, slot)| theta[*slot]);
                let omega = body
                    .omega
                    .iter()
                    .find(|(class, _)| *class == tag.wb_mode)
                    .map_or([0.0; 2], |(_, slots)| [theta[slots[0]], theta[slots[1]]]);
                let mut log_r = omega[0] + nuisance[1];
                let mut log_b = omega[1] + nuisance[2];
                let terms = &block.problem.terms[position];
                for term in terms {
                    let value = coefficients.get(term.index).copied().unwrap_or(0.0) * term.phi;
                    match term.component {
                        looklab_model::realization::ResponseComponent::WbR => log_r += value,
                        looklab_model::realization::ResponseComponent::WbB => log_b += value,
                        _ => {}
                    }
                }
                let active = &current;
                let a0 = tag.image.transform;
                let transform = a0.mul(&delta.transform());
                let context = ImageCtx {
                    transform,
                    a0,
                    space: block.problem.images[position].space,
                    exposure_scale: libm::pow(2.0, xi + nuisance[0]),
                    wb_r: libm::exp(log_r),
                    wb_b: libm::exp(log_b),
                    tone_clamp: active.tone_clamp,
                };
                let offset = self.column_offset;
                let columns = ColumnMap {
                    mode: None,
                    image: Some(offset + block.image[position][0]),
                    wb_r: Some(offset + block.image[position][1]),
                    wb_b: Some(offset + block.image[position][2]),
                    clip: None,
                    exposure_extra: body
                        .xi
                        .iter()
                        .find(|(mode, _)| *mode == tag.image.exposure_mode)
                        .map(|(_, slot)| offset + *slot),
                    wb_r_extra: body
                        .omega
                        .iter()
                        .find(|(class, _)| *class == tag.wb_mode)
                        .map(|(_, slots)| offset + slots[0]),
                    wb_b_extra: body
                        .omega
                        .iter()
                        .find(|(class, _)| *class == tag.wb_mode)
                        .map(|(_, slots)| offset + slots[1]),
                    clip_extra: Some(offset + block.clip),
                    delta: Some(body.delta.map(|slot| offset + slot)),
                    second: false,
                    curvature,
                    clip_geometry: crate::predict::ClipGeometry::Linear,
                };
                let mut evaluated = evaluate_sample(
                    &active.look,
                    &block.problem.layout,
                    &context,
                    &columns,
                    sample.rgb,
                    theta[block.clip],
                    1.0,
                    &active.slopes,
                    terms,
                    &sample.target,
                    &mut jac,
                );
                let prediction_curvature = if curvature {
                    evaluated.curvature.take()
                } else {
                    None
                };
                let penalty_values = evaluated.penalty.as_ref()?;
                if !feasible(&evaluated) {
                    return None;
                }
                let residual = evaluated.residual;
                let squared = residual[0] * residual[0]
                    + residual[1] * residual[1]
                    + residual[2] * residual[2];
                let contributor = contributor_index(&self.contributors, tag.image.contributor);
                let variance = libm::exp(2.0 * sigma[contributor]);
                let weight = sample.weight;
                let alpha =
                    (self.options.fit.nu + 3.0) / (self.options.fit.nu * variance + squared);
                let contribution = weight * alpha;
                let retain_curvature = prediction_curvature.is_some();
                let mut raw_to_joint: Vec<(u32, u32)> = Vec::new();
                let mut firmware_raw: Vec<(u32, u32)> = Vec::new();
                let nu = self.options.fit.nu;
                let q = nu * variance + squared;
                let robust = if !evaluated.crossing && q > 0.0 && q.is_finite() {
                    weight * (-2.0 * (nu + 3.0) / (q * q))
                } else {
                    0.0
                };
                let penalty_gradient: [f64; DOMAIN_AXES] =
                    penalty_values.gradient.map(|value| weight * value);
                let penalty_gn: [[f64; DOMAIN_AXES]; DOMAIN_AXES] = penalty_values
                    .gn_hessian
                    .map(|row| row.map(|value| weight * value));
                mapped.clear();
                let mut firmware_tone = [0.0_f64; 3];
                let mut firmware_gain = [0.0_f64; 3];
                let mut firmware_tone_axis = [0.0_f64; DOMAIN_AXES];
                let mut firmware_gain_axis = [0.0_f64; DOMAIN_AXES];
                let gain_end = family.layout.g.start + S_COEFS + VOLUME_COEFS;
                for (index, (column, derivative)) in jac.cols.iter().zip(&jac.derivs).enumerate() {
                    let column = *column as usize;
                    if column == family.layout.tone_c0 {
                        for channel in 0..3 {
                            firmware_tone[channel] += derivative[channel];
                        }
                        for (axis, value) in firmware_tone_axis.iter_mut().enumerate() {
                            *value += evaluated.axis_terms[index][axis];
                        }
                    } else if column >= family.layout.g.start && column < gain_end {
                        for channel in 0..3 {
                            firmware_gain[channel] += derivative[channel];
                        }
                        for (axis, value) in firmware_gain_axis.iter_mut().enumerate() {
                            *value += evaluated.axis_terms[index][axis];
                        }
                    }
                    let joint = if column >= self.column_offset {
                        (column - self.column_offset) as u32
                    } else if column < block.problem.layout.residual.end {
                        family.look_joint.get(column).copied().unwrap_or(u32::MAX)
                    } else if column >= block.problem.layout.response.start {
                        block
                            .response
                            .get(column - block.problem.layout.response.start)
                            .map(|value| *value as u32)
                            .unwrap_or(u32::MAX)
                    } else {
                        u32::MAX
                    };
                    if joint == u32::MAX || joint as usize >= self.dim {
                        continue;
                    }
                    if retain_curvature {
                        raw_to_joint.push((column as u32, joint));
                    }
                    let term = derivative[0] * residual[0]
                        + derivative[1] * residual[1]
                        + derivative[2] * residual[2];
                    mapped.push((joint, *derivative, term, evaluated.axis_terms[index]));
                }
                if let Some((_, range)) = family.firmware.iter().find(|(id, _)| *id == tag.firmware)
                {
                    let tone_term = firmware_tone[0] * residual[0]
                        + firmware_tone[1] * residual[1]
                        + firmware_tone[2] * residual[2];
                    mapped.push((
                        range[0] as u32,
                        firmware_tone,
                        tone_term,
                        firmware_tone_axis,
                    ));
                    if retain_curvature {
                        firmware_raw.push((family.layout.tone_c0 as u32, range[0] as u32));
                    }
                    let gain_term = firmware_gain[0] * residual[0]
                        + firmware_gain[1] * residual[1]
                        + firmware_gain[2] * residual[2];
                    mapped.push((
                        range[1] as u32,
                        firmware_gain,
                        gain_term,
                        firmware_gain_axis,
                    ));
                    if retain_curvature {
                        for local in family.layout.g.start..gain_end {
                            firmware_raw.push((local as u32, range[1] as u32));
                        }
                    }
                }
                let row_curvature = match prediction_curvature {
                    Some(prediction) => Some(RowCurvature {
                        curvature: prediction
                            .contract(
                                [
                                    contribution * residual[0],
                                    contribution * residual[1],
                                    contribution * residual[2],
                                ],
                                weight,
                            )
                            .ok()?,
                        raw_to_joint,
                        firmware_raw,
                    }),
                    None => None,
                };
                visitor(
                    &mapped,
                    &penalty_gn,
                    NativeRow {
                        image: block.image_slot[position] as u32,
                        weight: contribution,
                        robust,
                        sample_weight: weight,
                        squared,
                        contributor,
                        variance,
                        penalty_value: penalty_values.value,
                        penalty_gradient,
                        curvature: row_curvature,
                    },
                )?;
            }
            base += count;
        }
        Some(())
    }
}

/// One evaluation of the component objective and its derivatives at `theta`.
///
/// `rows` and `row_curvatures` are empty for
/// [`ComponentProblem::sweep_with_rows`], which moves each evaluated row to its
/// visitor instead of retaining it.
pub(super) struct Sweep {
    pub(super) cost: f64,
    /// `(weight, squared residual)` per contributor, for the sigma profile.
    pub(super) pairs: Vec<Vec<(f64, f64)>>,
    #[cfg(all(test, feature = "synth"))]
    pub(super) rows: Vec<JointRow>,
    #[cfg(all(test, feature = "synth"))]
    pub(super) row_curvatures: Vec<RowCurvature>,
    pub(super) rhs: Vec<f64>,
    pub(super) fixed: Vec<f64>,
    pub(super) floor: Vec<f64>,
    pub(super) penalty: Vec<(u32, u32, f64)>,
    pub(super) penalty_diagonal: Vec<f64>,
    pub(super) data_diagonal: Vec<f64>,
}

/// A linearization of the component objective at one accepted state.
pub(super) struct ComponentLinearization {
    pub(super) model: JointModel<'static>,
    pub(super) cost: f64,
    /// `(weight, squared residual)` per contributor, for the sigma profile.
    pub(super) pairs: Vec<Vec<(f64, f64)>>,
    rows: ComponentRows,
    pub(super) raw_len: usize,
}

enum ComponentRows {
    Bounded(Rc<row_source::ComponentRowSource>),
    #[cfg(all(test, feature = "synth"))]
    Retained(Vec<RowCurvature>),
}

impl ComponentLinearization {
    pub(super) fn derivative_stats(&self) -> Option<row_source::RowSourceStats> {
        match &self.rows {
            ComponentRows::Bounded(source) => Some(source.stats()),
            #[cfg(all(test, feature = "synth"))]
            ComponentRows::Retained(_) => None,
        }
    }

    /// Exact analytic curvature-vector product: the Gauss-Newton/robust model plus
    /// every sample's prediction and penalty second-order term.
    pub(super) fn apply(
        &self,
        direction: &[f64],
        out: &mut [f64],
        raw_direction: &mut [f64],
        raw_out: &mut [f64],
        scratch: &mut crate::predict::CurvatureScratch,
    ) -> bool {
        self.model.apply_undamped(direction, out);
        match &self.rows {
            ComponentRows::Bounded(source) => {
                if source.add_robust(direction, out).is_err()
                    || !source.add_analytic(direction, out, raw_direction, raw_out, scratch)
                {
                    return false;
                }
            }
            #[cfg(all(test, feature = "synth"))]
            ComponentRows::Retained(row_curvatures) => {
                for row in &self.model.rows {
                    let mut projection = 0.0_f64;
                    for ((column, _), term) in row.columns.iter().zip(&row.robust_terms) {
                        projection += term * direction[*column as usize];
                    }
                    let radial = row.robust * projection;
                    for ((column, _), term) in row.columns.iter().zip(&row.robust_terms) {
                        out[*column as usize] += radial * term;
                    }
                }
                for row in row_curvatures {
                    // `add_hvp` reads and writes only the indices `touched` reports, so
                    // clearing those beats clearing the whole raw buffer per sample.
                    for index in row.curvature.touched() {
                        raw_direction[index] = 0.0;
                        raw_out[index] = 0.0;
                    }
                    for (raw, _) in row.raw_to_joint.iter().chain(&row.firmware_raw) {
                        raw_direction[*raw as usize] = 0.0;
                        raw_out[*raw as usize] = 0.0;
                    }
                    for (raw, joint) in &row.raw_to_joint {
                        raw_direction[*raw as usize] += direction[*joint as usize];
                    }
                    for (raw, joint) in &row.firmware_raw {
                        raw_direction[*raw as usize] += direction[*joint as usize];
                    }
                    if row.curvature.prepare_scratch(scratch).is_err() {
                        return false;
                    }
                    if row
                        .curvature
                        .add_hvp_unchecked(raw_direction, raw_out, scratch)
                        .is_err()
                    {
                        return false;
                    }
                    let finite = row
                        .curvature
                        .touched()
                        .all(|index| raw_out[index].is_finite())
                        && row
                            .raw_to_joint
                            .iter()
                            .chain(&row.firmware_raw)
                            .all(|(raw, _)| raw_out[*raw as usize].is_finite());
                    if !finite {
                        return false;
                    }
                    for (raw, joint) in row.raw_to_joint.iter().chain(&row.firmware_raw) {
                        out[*joint as usize] += raw_out[*raw as usize];
                    }
                }
            }
        }
        out.iter().all(|value| value.is_finite())
    }
}

impl ComponentProblem {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build(
        input: &HierInput,
        members: &[usize],
        state_indices: &[Vec<usize>],
        body_states: &[BodyState],
        realization_states: &[RealizationState],
        family_theta: &std::collections::BTreeMap<LookId, Vec<f64>>,
        family_lambdas: &std::collections::BTreeMap<LookId, StageLambdas>,
        firmware: &std::collections::BTreeMap<FamilyFirmwareId, [f64; super::FIRMWARE_PARAMETERS]>,
        gauge: &ComponentGauge,
        designated: &[bool],
        sigma: &[f64],
        contributors: &[super::ContributorId],
        options: &HierOptions,
    ) -> Option<Self> {
        let mut family_ids: Vec<LookId> = Vec::new();
        for &body_index in members {
            for realization in &input.bodies[body_index].realizations {
                if !family_ids.contains(&realization.target.family) {
                    family_ids.push(realization.target.family.clone());
                }
            }
        }
        family_ids.sort();
        if family_ids.is_empty() {
            return None;
        }

        let mut realization_blocks: Vec<RealizationBlock> = Vec::new();
        let mut body_blocks: Vec<BodyBlock> = Vec::new();
        let mut body_data = Vec::with_capacity(members.len());
        let mut family_problems: Vec<Vec<usize>> = vec![Vec::new(); family_ids.len()];
        for &body_index in members {
            let body = &input.bodies[body_index];
            let body_state = &body_states[body_index];
            let mut modes: Vec<ExposureModeId> = Vec::new();
            let mut wb_modes: Vec<WbModeClass> = Vec::new();
            let mut active_images = 0usize;
            for (realization_index, realization) in body.realizations.iter().enumerate() {
                let Some(family) = family_ids
                    .iter()
                    .position(|id| *id == realization.target.family)
                else {
                    continue;
                };
                let state_index = state_indices[body_index][realization_index];
                let state = &realization_states[state_index];
                let active: Vec<usize> = realization
                    .images
                    .iter()
                    .enumerate()
                    .filter(|(_, tag)| tag.image.intent == ImageIntent::Native)
                    .map(|(index, _)| index)
                    .collect();
                if active.is_empty() {
                    continue;
                }
                active_images += active.len();
                for index in &active {
                    let mode = realization.images[*index].image.exposure_mode;
                    if !modes.contains(&mode) {
                        modes.push(mode);
                    }
                    let wb = realization.images[*index].wb_mode;
                    if !wb_modes.contains(&wb) {
                        wb_modes.push(wb);
                    }
                }
                let template = state.response.clone().or_else(|| realization.model.clone());
                let filtered: Vec<crate::types::FitImage> = active
                    .iter()
                    .map(|index| {
                        let mut image = realization.images[*index].image.clone();
                        if let Some(weights) = image.stage_weights.body(FitStage::Native) {
                            image.trust_weight = weights.trust_weight;
                            image.sample_trust = weights.sample_trust.clone();
                        }
                        image.exposure_hint = body_state
                            .xi(realization.images[*index].image.exposure_mode)
                            + image.exposure_hint.clamp(-8.0, 8.0);
                        image
                    })
                    .collect();
                let rows: Vec<crate::problem::RowModel<'_>> = active
                    .iter()
                    .map(|index| {
                        let tag = &realization.images[*index];
                        crate::problem::RowModel {
                            group: 0,
                            model: template.as_ref(),
                            clip_k: 0.0,
                            firmware: [0.0; 2],
                            eligible_transform: tag.image.transform,
                            eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                        }
                    })
                    .collect();
                let problem = Problem::new_with_rows(&filtered, &rows, &options.fit).ok()?;
                let tags: Vec<HierImage> = active
                    .iter()
                    .map(|index| realization.images[*index].clone())
                    .collect();
                let recipe_active: Vec<usize> = realization
                    .images
                    .iter()
                    .enumerate()
                    .filter(|(_, tag)| tag.image.intent == ImageIntent::Recipe)
                    .map(|(index, _)| index)
                    .collect();
                let recipe = if recipe_active.is_empty() {
                    None
                } else {
                    let recipe_images: Vec<crate::types::FitImage> = recipe_active
                        .iter()
                        .map(|index| {
                            let mut image = realization.images[*index].image.clone();
                            if let Some(weights) = image.stage_weights.body(FitStage::Published) {
                                image.trust_weight = weights.trust_weight;
                                image.sample_trust = weights.sample_trust.clone();
                            }
                            image.exposure_hint = body_state
                                .xi(realization.images[*index].image.exposure_mode)
                                + image.exposure_hint.clamp(-8.0, 8.0);
                            image
                        })
                        .collect();
                    let recipe_rows: Vec<crate::problem::RowModel<'_>> = recipe_active
                        .iter()
                        .map(|index| {
                            let tag = &realization.images[*index];
                            crate::problem::RowModel {
                                group: 0,
                                model: template.as_ref(),
                                clip_k: 0.0,
                                firmware: [0.0; 2],
                                eligible_transform: tag.image.transform,
                                eligible_hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                            }
                        })
                        .collect();
                    Problem::new_with_rows(&recipe_images, &recipe_rows, &options.fit).ok()
                };
                let recipe_tags: Vec<HierImage> = recipe_active
                    .iter()
                    .map(|index| realization.images[*index].clone())
                    .collect();
                let recipe_nuisances: Vec<[f64; 3]> = recipe_active
                    .iter()
                    .map(|index| state.nuisances.get(*index).copied().unwrap_or([0.0; 3]))
                    .collect();
                let lambdas = family_lambdas
                    .get(&realization.target.family)
                    .copied()
                    .unwrap_or(options.fit.initial_lambdas);
                let response_penalty = response_penalty_entries(&problem, &lambdas);
                family_problems[family].push(realization_blocks.len());
                realization_blocks.push(RealizationBlock {
                    body: body_blocks.len(),
                    family,
                    state_index,
                    problem,
                    recipe,
                    recipe_tags,
                    recipe_nuisances,
                    tags,
                    active,
                    clip: 0,
                    response: Vec::new(),
                    image: Vec::new(),
                    image_slot: Vec::new(),
                    response_penalty,
                });
            }
            body_blocks.push(BodyBlock {
                delta: [0; 6],
                xi: Vec::new(),
                omega: Vec::new(),
                active_images,
            });
            body_data.push(body.clone());
            let _ = wb_modes;
        }
        if realization_blocks.is_empty() {
            return None;
        }

        // Free residual coordinates from the current input support.
        let mut residual_free: Vec<Vec<bool>> = vec![Vec::new(); family_ids.len()];
        for (family, block_indices) in family_problems.iter().enumerate() {
            let mut support = vec![0.0_f64; RESIDUAL_COEFS];
            for &block_index in block_indices {
                residual_support(
                    &realization_blocks[block_index],
                    &body_index_map(members),
                    body_states,
                    sigma,
                    contributors,
                    &mut support,
                );
            }
            let peak = support.iter().copied().fold(0.0_f64, f64::max);
            residual_free[family] = support
                .iter()
                .map(|value| peak > 0.0 && *value >= 1e-4 * peak)
                .collect();
        }

        // Look blocks are contiguous per layer so each preconditioner group is a
        // contiguous joint range.
        let mut next = 0usize;
        let mut families = Vec::with_capacity(family_ids.len());
        for (family, id) in family_ids.iter().enumerate() {
            let layout = realization_blocks[family_problems[family][0]]
                .problem
                .layout
                .clone();
            let mut look_coords: Vec<usize> = vec![layout.tone_c0];
            look_coords.extend(layout.tone_beta.clone());
            look_coords.extend(layout.tint_a.clone());
            look_coords.extend(layout.tint_b.clone());
            look_coords.extend(layout.g.clone());
            look_coords.extend(layout.r.clone());
            look_coords.extend(layout.lambda.clone());
            for (local, free) in residual_free[family].iter().enumerate() {
                if *free {
                    look_coords.push(layout.residual.start + local);
                }
            }
            let mut look_joint = vec![u32::MAX; layout.total];
            let start = next;
            for &local in &look_coords {
                look_joint[local] = next as u32;
                next += 1;
            }
            let mut firmware_ids: Vec<FirmwareId> = Vec::new();
            for &block_index in &family_problems[family] {
                for tag in &realization_blocks[block_index].tags {
                    if !firmware_ids.contains(&tag.firmware) {
                        firmware_ids.push(tag.firmware.clone());
                    }
                }
            }
            firmware_ids.sort();
            let firmware: Vec<(FirmwareId, [usize; 2])> = firmware_ids
                .into_iter()
                .map(|firmware_id| {
                    let range = [next, next + 1];
                    next += 2;
                    (firmware_id, range)
                })
                .collect();
            let lambdas = family_lambdas
                .get(id)
                .copied()
                .unwrap_or(options.fit.initial_lambdas);
            families.push(FamilyBlock {
                id: id.clone(),
                layout,
                look_coords,
                look_joint,
                start,
                lambdas,
                residual_free: residual_free[family].clone(),
                firmware,
                firmware_prior_sd: options.firmware_prior_sd,
            });
        }
        let max_problem_total = realization_blocks
            .iter()
            .map(|block| block.problem.layout.total)
            .max()
            .unwrap_or(0);
        let outer_count = next;
        let mut bodies = Vec::with_capacity(members.len());
        for (local_body, &body_index) in members.iter().enumerate() {
            let body = &input.bodies[body_index];
            let mut delta = [0usize; 6];
            for slot in &mut delta {
                *slot = next;
                next += 1;
            }
            let mut xi = Vec::new();
            let mut omega = Vec::new();
            let is_designated = designated.get(body_index).copied().unwrap_or(false);
            for mode in unique_modes(&realization_blocks, local_body) {
                if is_designated && mode == gauge.exposure_mode {
                    continue;
                }
                xi.push((mode, next));
                next += 1;
            }
            for class in unique_wb_modes(&realization_blocks, local_body) {
                if is_designated && class == gauge.wb_mode {
                    continue;
                }
                omega.push((class, [next, next + 1]));
                next += 2;
            }
            bodies.push(BodyBlock {
                delta,
                xi,
                omega,
                active_images: body.realizations.iter().map(|r| r.images.len()).sum(),
            });
        }
        for block in realization_blocks.iter_mut() {
            block.clip = next;
            next += 1;
            block.response = (0..block.problem.parameter_ids.len())
                .map(|_| {
                    let index = next;
                    next += 1;
                    index
                })
                .collect();
        }
        let image_start = next;
        let mut image_slot = 0usize;
        for block in realization_blocks.iter_mut() {
            block.image = block
                .tags
                .iter()
                .map(|_| {
                    let range = [next, next + 1, next + 2];
                    next += 3;
                    range
                })
                .collect();
            block.image_slot = (0..block.tags.len())
                .map(|_| {
                    let slot = image_slot;
                    image_slot += 1;
                    slot
                })
                .collect();
        }
        let dim = next;

        let anchored =
            gauge.anchored_delta || members.iter().any(|index| input.bodies[*index].anchored());
        let gauge = if anchored {
            None
        } else {
            let total: f64 = bodies.iter().map(|body| body.active_images as f64).sum();
            if total <= 0.0 {
                None
            } else {
                let mut precision = f64::INFINITY;
                for &body_index in members {
                    let matrix = input.bodies[body_index]
                        .transform
                        .covariance()
                        .precision()
                        .ok()?;
                    precision = precision.min(delta_floor(&matrix));
                }
                (precision.is_finite() && precision > 0.0).then(|| GaugePrior {
                    delta: bodies.iter().map(|body| body.delta).collect(),
                    weights: bodies
                        .iter()
                        .map(|body| body.active_images as f64 / total)
                        .collect(),
                    precision,
                })
            }
        };

        let column_offset = dim.max(max_problem_total);
        let raw_len = column_offset + dim;
        let recipe_slots = if realization_blocks
            .iter()
            .any(|block| block.recipe.is_some())
        {
            let mut nuisance = vec![false; dim];
            for block in &realization_blocks {
                for range in &block.image {
                    for slot in range {
                        nuisance[*slot] = true;
                    }
                }
            }
            (0..dim).filter(|index| !nuisance[*index]).collect()
        } else {
            Vec::new()
        };
        let mut problem = ComponentProblem {
            definition: Arc::new(ComponentDefinition {
                families,
                bodies,
                body_index: members.to_vec(),
                body_data,
                realizations: realization_blocks,
                gauge,
                contributors: contributors.to_vec(),
                options: options.clone(),
                outer_count,
                image_start,
                dim,
                column_offset,
                raw_len,
                recipe_slots,
            }),
            sigma: sigma.to_vec(),
            theta: Vec::new(),
            recipe_checked: std::cell::Cell::new(false),
            cache_budget: std::sync::LazyLock::new(|| {
                Arc::new(DerivativeBudget::new(DERIVATIVE_CACHE_BYTES))
            }),
        };
        problem.seed_theta(family_theta, body_states, realization_states, firmware);
        Some(problem)
    }

    /// Freezes the current definition at `theta` and the problem's `sigma`.
    /// Created once per accepted linearization; the frozen source never reads
    /// later `theta`, `sigma` or recipe-feasibility mutations.
    pub(super) fn freeze_rows(&self, theta: &[f64]) -> FrozenRows {
        FrozenRows {
            definition: Arc::clone(&self.definition),
            theta: theta.to_vec(),
            sigma: self.sigma.clone(),
        }
    }

    fn seed_theta(
        &mut self,
        family_theta: &std::collections::BTreeMap<LookId, Vec<f64>>,
        body_states: &[BodyState],
        realization_states: &[RealizationState],
        firmware: &std::collections::BTreeMap<FamilyFirmwareId, [f64; super::FIRMWARE_PARAMETERS]>,
    ) {
        let mut theta = vec![0.0_f64; self.dim];
        for family in &self.families {
            let source = family_theta.get(&family.id);
            for (position, &local) in family.look_coords.iter().enumerate() {
                theta[family.start + position] = source
                    .and_then(|values| values.get(local).copied())
                    .unwrap_or(0.0);
            }
            for (firmware_id, range) in &family.firmware {
                let offset = firmware
                    .get(&FamilyFirmwareId {
                        family: family.id.clone(),
                        firmware: firmware_id.clone(),
                    })
                    .copied()
                    .unwrap_or([0.0; 2]);
                theta[range[0]] = offset[0];
                theta[range[1]] = offset[1];
            }
        }
        for (local_body, block) in self.bodies.iter().enumerate() {
            let state = &body_states[self.body_index[local_body]];
            for (slot, value) in block.delta.iter().zip(state.delta.params()) {
                theta[*slot] = value;
            }
            for (mode, slot) in &block.xi {
                theta[*slot] = state.xi(*mode);
            }
            for (class, slots) in &block.omega {
                let values = state.omega(*class);
                theta[slots[0]] = values[0];
                theta[slots[1]] = values[1];
            }
        }
        for block in &self.realizations {
            let state = &realization_states[block.state_index];
            theta[block.clip] = state.clip;
            for (position, slot) in block.response.iter().enumerate() {
                theta[*slot] = state.coefficients.get(position).copied().unwrap_or(0.0);
            }
            for (position, slot) in block.image.iter().enumerate() {
                let original = block.active[position];
                let nuisance = state.nuisances.get(original).copied().unwrap_or([0.0; 3]);
                theta[slot[0]] = nuisance[0];
                theta[slot[1]] = nuisance[1];
                theta[slot[2]] = nuisance[2];
            }
        }
        self.theta = theta;
    }

    pub(super) fn theta(&self) -> &[f64] {
        &self.theta
    }

    pub(super) fn set_theta(&mut self, theta: Vec<f64>) {
        self.theta = theta;
    }

    pub(super) fn set_sigma(&mut self, sigma: &[f64]) {
        self.sigma = sigma.to_vec();
    }

    pub(super) fn samples(&self) -> usize {
        self.realizations
            .iter()
            .map(|block| {
                block.problem.samples.len()
                    + block
                        .recipe
                        .as_ref()
                        .map_or(0, |recipe| recipe.samples.len())
            })
            .sum()
    }

    pub(super) fn objective(&self, theta: &[f64]) -> Option<f64> {
        let skip_recipe = self.recipe_unmoved(theta);
        self.sweep_inner(theta, false, skip_recipe, &mut |_, _| {})
            .map(|sweep| sweep.cost)
    }

    /// Whether `theta` leaves every coordinate the recipe rows read at the last
    /// accepted linearization point, whose recipe rows were feasible.
    fn recipe_unmoved(&self, theta: &[f64]) -> bool {
        !self.recipe_slots.is_empty()
            && self.recipe_checked.get()
            && self
                .recipe_slots
                .iter()
                .all(|slot| theta[*slot] == self.theta[*slot])
    }

    pub(super) fn linearize(&self) -> Result<ComponentLinearization, SolveFailure> {
        self.linearize_at(&self.theta)
    }

    pub(super) fn linearize_at(
        &self,
        theta: &[f64],
    ) -> Result<ComponentLinearization, SolveFailure> {
        self.linearize_with_budget(theta, Arc::clone(&self.cache_budget))
    }

    #[cfg(test)]
    fn linearize_with_cache(
        &self,
        theta: &[f64],
        cache_bytes: usize,
    ) -> Result<ComponentLinearization, SolveFailure> {
        self.linearize_with_budget(theta, Arc::new(DerivativeBudget::new(cache_bytes)))
    }

    fn linearize_with_budget(
        &self,
        theta: &[f64],
        budget: Arc<DerivativeBudget>,
    ) -> Result<ComponentLinearization, SolveFailure> {
        let frozen = self.freeze_rows(theta);
        let raw_len = frozen.raw_len();
        let mut cache = RowCache::with_budget(budget, frozen.sample_count());
        let images: Vec<Vec<usize>> = self
            .realizations
            .iter()
            .flat_map(|block| block.image.iter().map(|range| range.to_vec()))
            .collect();
        let mut accumulator = JointRowAccumulator::new(
            &images,
            self.dim,
            self.outer_count,
            self.image_start - self.outer_count,
        )?;
        let mut groups = row_groups::GroupAccumulator::new(&self.families, self.dim);
        let mut assembly_curvature_rows = 0;
        let sweep = self
            .sweep_with_rows(theta, false, &mut |row, curvature| {
                groups.push(&row);
                accumulator.push(&row, false);
                assembly_curvature_rows += usize::from(curvature.is_some());
                cache.push(cached_row::CachedRow { row, curvature });
            })
            .ok_or(SolveFailure::Nonfinite)?;
        let Sweep {
            cost,
            pairs,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            ..
        } = sweep;
        let source = Rc::new(row_source::ComponentRowSource::new(
            frozen,
            cache,
            assembly_curvature_rows,
        ));
        let mut model = JointModelParts {
            images,
            globals: (0..self.dim).collect(),
            rows: Vec::new(),
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            groups: groups.finish(&self.families),
            outer_count: self.outer_count,
            border_count: self.image_start - self.outer_count,
            image_width: 3,
            robust: false,
            second: false,
        }
        .into_model_with_accumulator(accumulator)?;
        model.set_row_source(source.clone())?;
        Ok(ComponentLinearization {
            model,
            cost,
            pairs,
            rows: ComponentRows::Bounded(source),
            raw_len,
        })
    }

    #[cfg(all(test, feature = "synth"))]
    fn linearize_retained(&self, theta: &[f64]) -> Result<ComponentLinearization, SolveFailure> {
        self.sweep(theta, true, false)
            .and_then(|sweep| self.assemble(sweep))
            .ok_or(SolveFailure::Nonfinite)
    }

    /// Objective value, gradient and curvature pieces at `theta`. `rows_wanted`
    /// also retains the joint rows and per-sample curvature used by the linear
    /// model; the trial path only needs the cost and the feasibility verdict.
    #[cfg(all(test, feature = "synth"))]
    fn sweep(&self, theta: &[f64], rows_wanted: bool, skip_recipe: bool) -> Option<Sweep> {
        if !rows_wanted {
            return self.sweep_inner(theta, false, skip_recipe, &mut |_, _| {});
        }
        let mut rows: Vec<JointRow> = Vec::new();
        let mut row_curvatures: Vec<RowCurvature> = Vec::new();
        let mut sweep = self.sweep_with_rows(theta, skip_recipe, &mut |row, curvature| {
            rows.push(row);
            if let Some(curvature) = curvature {
                row_curvatures.push(curvature);
            }
        })?;
        sweep.rows = rows;
        sweep.row_curvatures = row_curvatures;
        Some(sweep)
    }

    /// Validates every analytic row before a GN certificate can admit the state.
    /// Cache retention decisions cannot bypass this admission check.
    pub(super) fn sweep_with_rows(
        &self,
        theta: &[f64],
        skip_recipe: bool,
        visitor: &mut dyn FnMut(JointRow, Option<RowCurvature>),
    ) -> Option<Sweep> {
        self.sweep_inner(theta, true, skip_recipe, visitor)
    }

    fn sweep_inner(
        &self,
        theta: &[f64],
        rows_wanted: bool,
        skip_recipe: bool,
        visitor: &mut dyn FnMut(JointRow, Option<RowCurvature>),
    ) -> Option<Sweep> {
        let mut rhs = vec![0.0_f64; self.dim];
        let mut fixed = vec![0.0_f64; self.dim];
        let mut floor = vec![0.0_f64; self.dim];
        let mut data_diagonal = vec![0.0_f64; self.dim];
        let mut penalty_diagonal = vec![0.0_f64; self.dim];
        let mut penalty: Vec<(u32, u32, f64)> = Vec::new();
        let mut cost = 0.0;
        let mut pairs: Vec<Vec<(f64, f64)>> = vec![Vec::new(); self.contributors.len()];
        let mut gradient = vec![0.0_f64; self.dim];

        for family in &self.families {
            let (identity, smoothness) = look_prior(family);
            for (position, &local) in family.look_coords.iter().enumerate() {
                let joint = family.start + position;
                let (weight, mean) = identity[position];
                let _ = local;
                fixed[joint] += weight;
                floor[joint] += weight;
                let delta = theta[joint] - mean;
                gradient[joint] += weight * delta;
                cost += 0.5 * weight * delta * delta;
            }
            for &(row, column, value) in &smoothness {
                let row_joint = family.look_joint[row];
                let column_joint = family.look_joint[column];
                if row_joint == u32::MAX || column_joint == u32::MAX {
                    continue;
                }
                gradient[row_joint as usize] += value * theta[column_joint as usize];
                cost += 0.5 * value * theta[row_joint as usize] * theta[column_joint as usize];
                penalty.push((row_joint, column_joint, value));
                if row_joint == column_joint {
                    penalty_diagonal[row_joint as usize] += value;
                }
            }
        }

        for (local_body, body) in self.bodies.iter().enumerate() {
            let body_data = &self.body_data[local_body];
            let precision = body_data.transform.covariance().precision().ok()?;
            let params: [f64; 6] = core::array::from_fn(|index| theta[body.delta[index]]);
            let delta = Delta6::new(params).ok()?;
            let bound = delta_floor(&precision);
            for (row, values) in precision.iter().enumerate() {
                let joint = body.delta[row];
                fixed[joint] = values[row];
                floor[joint] = bound;
                for (column, value) in values.iter().enumerate() {
                    if column == row {
                        if *value != 0.0 {
                            penalty_diagonal[joint] += value;
                        }
                    } else if *value != 0.0 {
                        penalty.push((joint as u32, body.delta[column] as u32, *value));
                    }
                }
                gradient[joint] += values
                    .iter()
                    .enumerate()
                    .map(|(column, value)| value * params[column])
                    .sum::<f64>();
            }
            cost += 0.5
                * precision
                    .iter()
                    .enumerate()
                    .map(|(row, values)| {
                        values
                            .iter()
                            .enumerate()
                            .map(|(column, value)| value * params[row] * params[column])
                            .sum::<f64>()
                    })
                    .sum::<f64>();
            if !body_data.charts.is_empty() {
                let transform = body_data
                    .transform
                    .with_delta(delta, body_data.transform.covariance());
                let terms = looklab_body::chart_anchor_terms(
                    &transform,
                    &body_data.charts,
                    &self.options.anchor,
                );
                cost += terms.value;
                for (row, value) in terms.gradient.iter().enumerate() {
                    gradient[body.delta[row]] += value;
                }
                for (row, values) in terms.hessian.iter().enumerate() {
                    for (column, value) in values.iter().enumerate() {
                        if *value == 0.0 {
                            continue;
                        }
                        if row == column {
                            fixed[body.delta[row]] += value;
                            penalty_diagonal[body.delta[row]] += value;
                        } else {
                            penalty.push((
                                body.delta[row] as u32,
                                body.delta[column] as u32,
                                *value,
                            ));
                        }
                    }
                }
            }
            let mode_precision = 1.0
                / (self.options.fit.exposure_mode_prior_sd
                    * self.options.fit.exposure_mode_prior_sd);
            for (_, slot) in &body.xi {
                let value = theta[*slot];
                fixed[*slot] += mode_precision;
                floor[*slot] += mode_precision;
                gradient[*slot] += mode_precision * value;
                cost += 0.5 * mode_precision * value * value;
            }
            let wb_precision = 1.0 / (self.options.fit.wb_prior_sd * self.options.fit.wb_prior_sd);
            for (_, slots) in &body.omega {
                for slot in slots {
                    let value = theta[*slot];
                    fixed[*slot] += wb_precision;
                    floor[*slot] += wb_precision;
                    gradient[*slot] += wb_precision * value;
                    cost += 0.5 * wb_precision * value * value;
                }
            }
        }

        if let Some(gauge) = &self.gauge {
            let (value, prior_gradient, gauge_curvature) = gauge.terms(theta);
            cost += value;
            for (joint, term) in prior_gradient {
                gradient[joint] += term;
            }
            for (row, column, value) in gauge_curvature {
                if row == column {
                    fixed[row] += value;
                    penalty_diagonal[row] += value;
                } else {
                    penalty.push((row as u32, column as u32, value));
                }
            }
        }

        self.definition.visit_native(
            theta,
            &self.sigma,
            0,
            rows_wanted,
            &mut |mapped, penalty_gn, row| {
                let weight = row.sample_weight;
                let squared = row.squared;
                let variance = row.variance;
                let nu = self.options.fit.nu;
                cost += weight
                    * (0.5 * (nu + 3.0) * libm::log1p(squared / (nu * variance))
                        + 1.5 * libm::log(variance)
                        + row.penalty_value);
                if rows_wanted {
                    pairs[row.contributor].push((weight, squared));
                }
                let contribution = row.weight;
                for (joint, derivative, term, axis) in mapped {
                    let joint = *joint as usize;
                    data_diagonal[joint] += contribution
                        * (derivative[0] * derivative[0]
                            + derivative[1] * derivative[1]
                            + derivative[2] * derivative[2]);
                    let mut penalty_term = 0.0;
                    for (a, left) in axis.iter().enumerate() {
                        if *left == 0.0 {
                            continue;
                        }
                        penalty_term += row.penalty_gradient[a] * left;
                        for (b, right) in axis.iter().enumerate() {
                            data_diagonal[joint] += penalty_gn[a][b] * left * right;
                        }
                    }
                    gradient[joint] += contribution * term + penalty_term;
                }
                if rows_wanted {
                    let (joint_row, row_curvature) = row.into_row(mapped, penalty_gn);
                    visitor(joint_row, row_curvature);
                }
                Some(())
            },
        )?;

        // When `skip_recipe` is set, the accepted point's recipe rows were
        // feasible and no recipe input moved, so the trial keeps that verdict.
        if !skip_recipe {
            for block in &self.realizations {
                let Some(recipe) = &block.recipe else {
                    continue;
                };
                let family = &self.families[block.family];
                let delta = Delta6::new(core::array::from_fn(|index| {
                    theta[self.bodies[block.body].delta[index]]
                }))
                .ok()?;
                let recipe_coefficients: Vec<f64> = recipe
                    .parameter_ids
                    .iter()
                    .map(|id| {
                        block
                            .problem
                            .parameter_ids
                            .iter()
                            .position(|candidate| candidate == id)
                            .and_then(|position| block.response.get(position).copied())
                            .map_or(0.0, |joint| theta[joint])
                    })
                    .collect();
                let body = &self.bodies[block.body];
                let mut recipe_jac = Jac::default();
                let Some(first) = recipe.samples.first() else {
                    continue;
                };
                let builder = ActiveLookBuilder::new(
                    family,
                    theta,
                    recipe,
                    &block.recipe_tags,
                    &recipe_coefficients,
                );
                let mut active_position = first.image as usize;
                let mut current = builder.build(active_position);
                for sample in &recipe.samples {
                    let position = sample.image as usize;
                    if position != active_position {
                        // Drop the previous image's template before evaluating the next.
                        drop(current);
                        current = builder.build(position);
                        active_position = position;
                    }
                    let tag = &block.recipe_tags[position];
                    let nuisance = block.recipe_nuisances[position];
                    let xi = body
                        .xi
                        .iter()
                        .find(|(mode, _)| *mode == tag.image.exposure_mode)
                        .map_or(0.0, |(_, slot)| theta[*slot]);
                    let omega = body
                        .omega
                        .iter()
                        .find(|(class, _)| *class == tag.wb_mode)
                        .map_or([0.0; 2], |(_, slots)| [theta[slots[0]], theta[slots[1]]]);
                    let mut log_r = omega[0] + nuisance[1];
                    let mut log_b = omega[1] + nuisance[2];
                    for term in &recipe.terms[position] {
                        let value =
                            recipe_coefficients.get(term.index).copied().unwrap_or(0.0) * term.phi;
                        match term.component {
                            looklab_model::realization::ResponseComponent::WbR => log_r += value,
                            looklab_model::realization::ResponseComponent::WbB => log_b += value,
                            _ => {}
                        }
                    }
                    let active = &current;
                    let a0 = tag.image.transform;
                    let context = ImageCtx {
                        transform: a0.mul(&delta.transform()),
                        a0,
                        space: recipe.images[position].space,
                        exposure_scale: libm::pow(2.0, xi + nuisance[0]),
                        wb_r: libm::exp(log_r),
                        wb_b: libm::exp(log_b),
                        tone_clamp: active.tone_clamp,
                    };
                    let evaluated = evaluate_sample(
                        &active.look,
                        &recipe.layout,
                        &context,
                        &ColumnMap::default(),
                        sample.rgb,
                        theta[block.clip],
                        1.0,
                        &active.slopes,
                        &recipe.terms[position],
                        &sample.target,
                        &mut recipe_jac,
                    );
                    if evaluated.penalty.is_none() || !feasible(&evaluated) {
                        return None;
                    }
                }
            }
        }

        for block in &self.realizations {
            let (clip_mean, clip_sd) = self.options.fit.clip_prior;
            let precision = 1.0 / (clip_sd * clip_sd);
            let value = theta[block.clip] - clip_mean;
            gradient[block.clip] += precision * value;
            fixed[block.clip] += precision;
            floor[block.clip] += precision;
            cost += 0.5 * precision * value * value;
            for slot in &block.response {
                let value = theta[*slot];
                gradient[*slot] += super::RESPONSE_PRIOR_PRECISION * value;
                fixed[*slot] += super::RESPONSE_PRIOR_PRECISION;
                floor[*slot] += super::RESPONSE_PRIOR_PRECISION;
                cost += 0.5 * super::RESPONSE_PRIOR_PRECISION * value * value;
            }
            for &(row, column, value) in &block.response_penalty {
                let row_joint = block.response[row];
                let column_joint = block.response[column];
                gradient[row_joint] += value * theta[column_joint];
                cost += 0.5 * value * theta[row_joint] * theta[column_joint];
                penalty.push((row_joint as u32, column_joint as u32, value));
                if row == column {
                    penalty_diagonal[row_joint] += value;
                }
            }
            let exposure_precision =
                1.0 / (self.options.fit.exposure_prior_sd * self.options.fit.exposure_prior_sd);
            let wb_precision = 1.0 / (self.options.fit.wb_prior_sd * self.options.fit.wb_prior_sd);
            for (position, slot) in block.image.iter().enumerate() {
                let tag = &block.tags[position];
                let hint = tag.image.exposure_hint.clamp(-8.0, 8.0);
                let value = theta[slot[0]] - hint;
                gradient[slot[0]] += exposure_precision * value;
                fixed[slot[0]] += exposure_precision;
                floor[slot[0]] += exposure_precision;
                cost += 0.5 * exposure_precision * value * value;
                for channel in 1..3 {
                    let value = theta[slot[channel]];
                    gradient[slot[channel]] += wb_precision * value;
                    fixed[slot[channel]] += wb_precision;
                    floor[slot[channel]] += wb_precision;
                    cost += 0.5 * wb_precision * value * value;
                }
            }
        }

        for family in &self.families {
            for (_, range) in &family.firmware {
                for (index, slot) in range.iter().enumerate() {
                    let sd = family.firmware_prior_sd[index];
                    let precision = 1.0 / (sd * sd);
                    let value = theta[*slot];
                    gradient[*slot] += precision * value;
                    fixed[*slot] += precision;
                    floor[*slot] += precision;
                    cost += 0.5 * precision * value * value;
                }
            }
        }

        for (index, value) in gradient.iter().enumerate() {
            rhs[index] = -*value;
        }
        if !rows_wanted
            && fixed
                .iter()
                .chain(&floor)
                .chain(&rhs)
                .chain(&data_diagonal)
                .any(|value| !value.is_finite())
        {
            // The trial path rejects non-finite curvature exactly where the
            // linear model assembly would.
            return None;
        }
        if rows_wanted && theta == self.theta.as_slice() {
            self.recipe_checked.set(true);
        }
        Some(Sweep {
            cost,
            pairs,
            #[cfg(all(test, feature = "synth"))]
            rows: Vec::new(),
            #[cfg(all(test, feature = "synth"))]
            row_curvatures: Vec::new(),
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
        })
    }

    /// Assembles the joint linear model from one row-retaining sweep.
    #[cfg(all(test, feature = "synth"))]
    fn assemble(&self, sweep: Sweep) -> Option<ComponentLinearization> {
        let Sweep {
            cost,
            pairs,
            rows,
            row_curvatures,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
        } = sweep;
        let groups = self.groups(&rows);
        let model = JointModelParts {
            images: self
                .realizations
                .iter()
                .flat_map(|block| block.image.iter().map(|range| range.to_vec()))
                .collect(),
            globals: (0..self.dim).collect(),
            rows,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            groups,
            outer_count: self.outer_count,
            border_count: self.image_start - self.outer_count,
            image_width: 3,
            robust: false,
            second: false,
        }
        .into_model()
        .ok()?;
        Some(ComponentLinearization {
            model,
            cost,
            pairs,
            rows: ComponentRows::Retained(row_curvatures),
            raw_len: self.raw_len,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_back(
        &self,
        body_states: &mut [BodyState],
        realization_states: &mut [RealizationState],
        family_theta: &mut std::collections::BTreeMap<LookId, Vec<f64>>,
        firmware: &mut std::collections::BTreeMap<
            FamilyFirmwareId,
            [f64; super::FIRMWARE_PARAMETERS],
        >,
        look_map: &mut std::collections::BTreeMap<LookId, Look>,
    ) {
        for family in &self.families {
            let mut local = vec![0.0_f64; family.layout.total];
            for (position, &coord) in family.look_coords.iter().enumerate() {
                local[coord] = self.theta[family.start + position];
            }
            let look = family.layout.look(&local);
            look_map.insert(family.id.clone(), look.clone());
            family_theta.insert(family.id.clone(), fit::look_theta(&family.layout, &look));
            for (firmware_id, range) in &family.firmware {
                firmware.insert(
                    FamilyFirmwareId {
                        family: family.id.clone(),
                        firmware: firmware_id.clone(),
                    },
                    [self.theta[range[0]], self.theta[range[1]]],
                );
            }
        }
        for (local_body, block) in self.bodies.iter().enumerate() {
            let state = &mut body_states[self.body_index[local_body]];
            if let Ok(delta) =
                Delta6::new(core::array::from_fn(|slot| self.theta[block.delta[slot]]))
            {
                state.delta = delta;
            }
            for (mode, slot) in &block.xi {
                if let Some(entry) = state.xi.iter_mut().find(|(candidate, _)| candidate == mode) {
                    entry.1 = self.theta[*slot];
                } else {
                    state.xi.push((*mode, self.theta[*slot]));
                }
            }
            for (class, slots) in &block.omega {
                let values = [self.theta[slots[0]], self.theta[slots[1]]];
                if let Some(entry) = state
                    .omega
                    .iter_mut()
                    .find(|(candidate, _)| candidate == class)
                {
                    entry.1 = values;
                } else {
                    state.omega.push((*class, values));
                }
            }
        }
        for block in &self.realizations {
            let state = &mut realization_states[block.state_index];
            state.clip = self.theta[block.clip];
            for (position, slot) in block.response.iter().enumerate() {
                if position < state.coefficients.len() {
                    state.coefficients[position] = self.theta[*slot];
                } else {
                    state.coefficients.push(self.theta[*slot]);
                }
            }
            for (position, slot) in block.image.iter().enumerate() {
                let original = block.active[position];
                if original < state.nuisances.len() {
                    state.nuisances[original] = [
                        self.theta[slot[0]],
                        self.theta[slot[1]],
                        self.theta[slot[2]],
                    ];
                }
            }
        }
    }

    #[cfg(all(test, feature = "synth"))]
    fn groups(&self, rows: &[JointRow]) -> Vec<JointGroup> {
        let mut groups = Vec::new();
        for family in &self.families {
            let layers = [
                (family.layout.tone_c0, family.layout.tone_beta.end),
                (family.layout.tint_a.start, family.layout.tint_b.end),
                (family.layout.g.start, family.layout.g.end),
                (family.layout.r.start, family.layout.r.end),
                (family.layout.lambda.start, family.layout.lambda.end),
            ];
            let entries = look_penalty_entries(&family.layout, &family.lambdas);
            let mut in_group: Vec<(usize, [f64; 3], usize)> = Vec::new();
            for (local_start, local_end) in layers {
                let positions: Vec<usize> = family
                    .look_coords
                    .iter()
                    .enumerate()
                    .filter(|(_, local)| **local >= local_start && **local < local_end)
                    .map(|(position, _)| position)
                    .collect();
                if positions.is_empty() {
                    continue;
                }
                let start = family.start + positions[0];
                let width = positions.len();
                let mut matrix = vec![0.0_f64; width * width];
                for data in rows {
                    let penalty = data.penalty.as_ref();
                    let gn = penalty.and_then(|penalty| penalty.gn());
                    in_group.clear();
                    for (index, (joint, derivative)) in data.columns.iter().enumerate() {
                        let joint = *joint as usize;
                        if joint >= start && joint < start + width {
                            in_group.push((joint - start, *derivative, index));
                        }
                    }
                    for left in &in_group {
                        for right in &in_group {
                            let mut curvature = 0.0;
                            if let (Some(gn), Some(payload)) = (gn, penalty) {
                                let left_axis = payload.axis(left.2);
                                let right_axis = payload.axis(right.2);
                                for (axis, left_axis) in left_axis.iter().enumerate() {
                                    if *left_axis == 0.0 {
                                        continue;
                                    }
                                    for (other, right_axis) in right_axis.iter().enumerate() {
                                        curvature +=
                                            gn[axis * DOMAIN_AXES + other] * left_axis * right_axis;
                                    }
                                }
                            }
                            // The eliminated image and border blocks are the Schur complement of
                            // the Gauss-Newton metric, which carries no Student-t rank-1 term.
                            // Folding that negative term into a group block here would leave the
                            // reduced principal block indefinite and force the block fallback.
                            matrix[left.0 * width + right.0] +=
                                data.weight * dot3(left.1, right.1) + curvature;
                        }
                    }
                }
                for &(row, column, value) in &entries {
                    let row_joint = family.look_joint[row];
                    let column_joint = family.look_joint[column];
                    if row_joint == u32::MAX || column_joint == u32::MAX {
                        continue;
                    }
                    let row_joint = row_joint as usize;
                    let column_joint = column_joint as usize;
                    if row_joint >= start
                        && row_joint < start + width
                        && column_joint >= start
                        && column_joint < start + width
                    {
                        matrix[(row_joint - start) * width + (column_joint - start)] += value;
                    }
                }
                groups.push(JointGroup { start, matrix });
            }
            let mut residual = vec![0.0_f64; family.look_coords.len()];
            for data in rows {
                for (joint, derivative) in &data.columns {
                    let joint = *joint as usize;
                    if joint < family.start || joint >= family.start + family.look_coords.len() {
                        continue;
                    }
                    let position = joint - family.start;
                    if family.look_coords[position] < family.layout.residual.start {
                        continue;
                    }
                    // The residual preconditioner block is the Gauss-Newton diagonal; the
                    // Student-t rank-1 term belongs to the analytic operator, not this metric.
                    residual[position] += data.weight * dot3(*derivative, *derivative);
                }
            }
            for (position, value) in residual.into_iter().enumerate() {
                if family.look_coords[position] < family.layout.residual.start {
                    continue;
                }
                groups.push(JointGroup {
                    start: family.start + position,
                    matrix: vec![value.max(1e-12)],
                });
            }
            for (_, range) in &family.firmware {
                let mut matrix = vec![0.0_f64; 4];
                for data in rows {
                    let penalty = data.penalty.as_ref();
                    let gn = penalty.and_then(|penalty| penalty.gn());
                    for left in 0..2 {
                        let Some(a) = data
                            .columns
                            .iter()
                            .position(|(column, _)| *column as usize == range[left])
                        else {
                            continue;
                        };
                        for right in 0..2 {
                            let Some(b) = data
                                .columns
                                .iter()
                                .position(|(column, _)| *column as usize == range[right])
                            else {
                                continue;
                            };
                            let mut curvature = 0.0;
                            if let (Some(gn), Some(payload)) = (gn, penalty) {
                                let left_axis = payload.axis(a);
                                let right_axis = payload.axis(b);
                                for (axis, left_axis) in left_axis.iter().enumerate() {
                                    if *left_axis == 0.0 {
                                        continue;
                                    }
                                    for (other, right_axis) in right_axis.iter().enumerate() {
                                        curvature +=
                                            gn[axis * DOMAIN_AXES + other] * left_axis * right_axis;
                                    }
                                }
                            }
                            matrix[left * 2 + right] += data.weight
                                * dot3(data.columns[a].1, data.columns[b].1)
                                + curvature;
                        }
                    }
                }
                groups.push(JointGroup {
                    start: range[0],
                    matrix,
                });
            }
        }
        groups
    }
}

#[allow(clippy::type_complexity)]
fn look_prior(family: &FamilyBlock) -> (Vec<(f64, f64)>, Vec<(usize, usize, f64)>) {
    let identity = family
        .look_coords
        .iter()
        .map(|local| fit::look_identity_diagonal(&family.layout, *local))
        .collect();
    let mut entries = look_penalty_entries(&family.layout, &family.lambdas);
    let (residual_entries, _) =
        residual_prior_entries(&family.residual_free, 2.0 * family.lambdas.residual);
    for (row, column, value) in residual_entries {
        entries.push((
            family.layout.residual.start + row,
            family.layout.residual.start + column,
            value,
        ));
    }
    (identity, entries)
}

fn delta_floor(precision: &[[f64; 6]; 6]) -> f64 {
    let mut floor = f64::INFINITY;
    for (row, values) in precision.iter().enumerate() {
        let mut bound = values[row];
        for (column, value) in values.iter().enumerate() {
            if column != row {
                bound -= value.abs();
            }
        }
        floor = floor.min(bound);
    }
    floor
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn response_coefficients(block: &RealizationBlock, theta: &[f64]) -> Vec<f64> {
    block.response.iter().map(|slot| theta[*slot]).collect()
}

struct ActiveLook {
    look: Look,
    slopes: [f64; TONE_COEFS],
    tone_clamp: [ToneClamp; TONE_COEFS],
}

/// Per-realization preparation for evaluated Looks: the family base Look and the
/// firmware offsets are built once, and [`Self::build`] realizes one image at a time.
/// Callers keep only the template of the current image, so the workspace does not
/// scale with the number of images.
struct ActiveLookBuilder<'a> {
    problem: &'a Problem,
    tags: &'a [HierImage],
    coefficients: &'a [f64],
    base: Look,
    firmware: Vec<(FirmwareId, [f64; 2])>,
}

impl<'a> ActiveLookBuilder<'a> {
    fn new(
        family: &FamilyBlock,
        theta: &[f64],
        problem: &'a Problem,
        tags: &'a [HierImage],
        coefficients: &'a [f64],
    ) -> Self {
        let mut local = vec![0.0_f64; family.layout.total];
        for (position, &coord) in family.look_coords.iter().enumerate() {
            local[coord] = theta[family.start + position];
        }
        Self {
            problem,
            tags,
            coefficients,
            base: family.layout.look(&local),
            firmware: firmware_offsets(family, theta),
        }
    }

    fn build(&self, position: usize) -> ActiveLook {
        let tag = &self.tags[position];
        let offset = self
            .firmware
            .iter()
            .find(|(id, _)| *id == tag.firmware)
            .map_or([0.0; 2], |(_, value)| *value);
        let mut look = firmware_look(&self.base, offset);
        let mut delta = Delta::default();
        for term in &self.problem.terms[position] {
            if let Some(layer) = term.component.layer() {
                let value = self.coefficients.get(term.index).copied().unwrap_or(0.0);
                delta.add(layer, term.feature, value * term.phi);
            }
        }
        let tone_clamp = match look.tone.betas() {
            Some(beta)
                if self.problem.terms[position].iter().any(|term| {
                    term.component == looklab_model::realization::ResponseComponent::Tone
                        && term.feature > 0
                }) =>
            {
                crate::problem::response_tone_clamp(
                    core::array::from_fn(|k| beta[k]),
                    &self.problem.terms[position],
                    self.coefficients,
                )
            }
            _ => [ToneClamp::Interior; TONE_COEFS],
        };
        let slopes = tone_slopes(&look);
        look = delta.apply(&look).unwrap_or(look);
        ActiveLook {
            look,
            slopes,
            tone_clamp,
        }
    }
}

fn firmware_offsets(family: &FamilyBlock, theta: &[f64]) -> Vec<(FirmwareId, [f64; 2])> {
    family
        .firmware
        .iter()
        .map(|(id, range)| (id.clone(), [theta[range[0]], theta[range[1]]]))
        .collect()
}

fn residual_support(
    block: &RealizationBlock,
    body_index: &[usize],
    body_states: &[BodyState],
    sigma: &[f64],
    contributors: &[super::ContributorId],
    support: &mut [f64],
) {
    let state = &body_states[body_index[block.body]];
    let mut jac = Jac::default();
    for sample in &block.problem.samples {
        let position = sample.image as usize;
        let tag = &block.tags[position];
        let exposure = state.xi(tag.image.exposure_mode);
        let omega = state.omega(tag.wb_mode);
        let a0 = tag.image.transform;
        let transform = a0.mul(&state.delta.transform());
        let context = ImageCtx {
            transform,
            a0,
            space: block.problem.images[position].space,
            exposure_scale: libm::pow(2.0, exposure),
            wb_r: libm::exp(omega[0]),
            wb_b: libm::exp(omega[1]),
            tone_clamp: [ToneClamp::Interior; TONE_COEFS],
        };
        let evaluated = evaluate_sample(
            &Look::colorimetric(),
            &block.problem.layout,
            &context,
            &ColumnMap::default(),
            sample.rgb,
            0.03,
            1.0,
            &[1.0; TONE_COEFS],
            &[],
            &sample.target,
            &mut jac,
        );
        let residual = evaluated.residual;
        let squared =
            residual[0] * residual[0] + residual[1] * residual[1] + residual[2] * residual[2];
        let contributor = contributor_index(contributors, tag.image.contributor);
        let variance = libm::exp(2.0 * sigma[contributor]);
        let contribution = sample.weight * (4.0 + 3.0) / (4.0 * variance + squared);
        for (m, node) in evaluated.residual_indices.iter().enumerate() {
            let weight = evaluated.residual_weights[m];
            for channel in 0..3 {
                support[*node * 3 + channel] += contribution * weight * weight;
            }
        }
    }
}

fn feasible(evaluated: &crate::predict::EvalOutput) -> bool {
    let Some(penalty) = evaluated.penalty.as_ref() else {
        return false;
    };
    penalty.value.is_finite()
        && penalty.gradient.iter().all(|value| value.is_finite())
        && penalty
            .hessian
            .iter()
            .flatten()
            .all(|value| value.is_finite())
        && penalty
            .gn_hessian
            .iter()
            .flatten()
            .all(|value| value.is_finite())
        && evaluated
            .axis_terms
            .iter()
            .all(|axis| axis.iter().all(|value| value.is_finite()))
}

fn unique_modes(blocks: &[RealizationBlock], body: usize) -> Vec<ExposureModeId> {
    let mut modes = Vec::new();
    for block in blocks.iter().filter(|block| block.body == body) {
        for tag in &block.tags {
            let mode = tag.image.exposure_mode;
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
    }
    modes
}

fn unique_wb_modes(blocks: &[RealizationBlock], body: usize) -> Vec<WbModeClass> {
    let mut modes = Vec::new();
    for block in blocks.iter().filter(|block| block.body == body) {
        for tag in &block.tags {
            let mode = tag.wb_mode;
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
    }
    modes
}

fn body_index_map(members: &[usize]) -> Vec<usize> {
    members.to_vec()
}

#[cfg(all(test, feature = "synth"))]
mod tests {
    use super::*;
    use crate::synth::{MultiBodyConfig, multi_body};

    #[test]
    fn cache_budget_preserves_tone_response_boundary_admissibility() {
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .expect("schema");
        let sim = looklab_schema::SimKey::new("classic_chrome").expect("sim");
        let mut model =
            looklab_model::realization::ControlResponseModel::zeroed(&schema, 1, &sim, 1)
                .expect("model");
        let index = model
            .controls
            .iter()
            .position(|control| !control.values.is_empty())
            .expect("control");
        model.controls = vec![model.controls.swap_remove(index)];
        model.controls[0].values.truncate(1);
        model.controls[0].affects = vec![looklab_model::realization::Affect::Tone];
        model.wb.controls.clear();
        model.exposure.modes.clear();
        model.exposure.steps.clear();
        let (component, mut theta) = fixture_with_rows_and_model(4, Some(model));
        let controlled = component
            .realizations
            .iter()
            .position(|block| !block.response.is_empty())
            .expect("controlled realization");
        let boundary_start: usize = component
            .realizations
            .iter()
            .take(controlled)
            .map(|block| block.problem.samples.len())
            .sum();
        let budgets = [0, 1, 256 * 1024, DERIVATIVE_CACHE_BYTES];
        for budget in budgets {
            let valid = component
                .linearize_with_cache(&theta, budget)
                .expect("valid response state");
            if budget == 256 * 1024 {
                let stats = valid.derivative_stats().expect("cache stats");
                assert!(stats.cached_rows > 0 && stats.cached_rows < boundary_start);
            }
        }
        let block = &component.realizations[controlled];
        let family = &component.families[block.family];
        let term = block.problem.terms[0]
            .iter()
            .find(|term| {
                term.component == looklab_model::realization::ResponseComponent::Tone
                    && term.feature == TONE_COEFS as u32
            })
            .expect("tone response");
        assert_eq!(term.phi, 1.0);
        let beta = crate::layout::softplus(
            theta[family.look_joint[family.layout.tone_beta.end - 1] as usize],
        );
        theta[block.response[term.index]] = -beta;
        assert!(component.objective(&theta).is_some());
        let reference = component.linearize_retained(&theta).is_ok();
        for budget in budgets {
            assert_eq!(
                component.linearize_with_cache(&theta, budget).is_ok(),
                reference,
                "cache budget {budget} changed analytic admissibility"
            );
        }
    }

    fn fixture() -> (ComponentProblem, Vec<f64>) {
        fixture_with_rows(4)
    }

    fn fixture_with_rows(samples_per_image: usize) -> (ComponentProblem, Vec<f64>) {
        fixture_with_rows_and_model(samples_per_image, None)
    }

    fn fixture_with_rows_and_model(
        samples_per_image: usize,
        model: Option<looklab_model::realization::ControlResponseModel>,
    ) -> (ComponentProblem, Vec<f64>) {
        let data = multi_body(&MultiBodyConfig {
            seed: 0x51e2_0021,
            bodies: 3,
            images_per_body: 2,
            samples_per_image,
            noise_ucs: 0.35,
            exposure_modes: 2,
            wb_modes: 2,
            firmware: 1,
            ..MultiBodyConfig::default()
        });
        let mut input = data.body_data();
        if let Some(model) = model {
            let control = &model.controls[0];
            let realization = input
                .bodies
                .last_mut()
                .expect("body")
                .realizations
                .last_mut()
                .expect("realization");
            for tag in &mut realization.images {
                tag.image
                    .settings
                    .set(control.key.clone(), control.values[0].value.clone());
            }
            realization.model = Some(model);
        }
        let state_indices = super::super::state_indices(&input.bodies);
        let mut body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
        for (index, synth) in data.bodies.iter().enumerate() {
            body_states[index].delta = synth.truth_delta;
            body_states[index].xi = synth.truth_exposure.clone();
            body_states[index].omega = synth.truth_wb.clone();
        }
        let mut realization_states: Vec<RealizationState> = input
            .bodies
            .iter()
            .flat_map(|body| {
                body.realizations
                    .iter()
                    .map(|realization| RealizationState::initial(realization, data.clip_k))
            })
            .collect();
        for (index, synth) in data.bodies.iter().enumerate() {
            for (position, realization) in input.bodies[index].realizations.iter().enumerate() {
                let state_index = state_indices[index][position];
                let mut nuisances = Vec::with_capacity(realization.images.len());
                for tag in &realization.images {
                    let found = synth
                        .images
                        .iter()
                        .position(|image| {
                            image.image.exposure_mode == tag.image.exposure_mode
                                && image.wb_mode == tag.wb_mode
                                && image.image.samples.n() == tag.image.samples.n()
                        })
                        .unwrap_or(0);
                    nuisances.push(synth.image_nuisances[found]);
                }
                realization_states[state_index].nuisances = nuisances;
            }
        }
        let groups = super::super::components(&input.bodies);
        let bindings = super::super::gauge_bindings(&input.bodies, &groups, &[], &[])
            .expect("component gauges");
        let gauges: Vec<ComponentGauge> = bindings
            .iter()
            .map(|binding| binding.gauge.clone())
            .collect();
        let designated = super::super::designated_bodies(&input.bodies, &gauges);
        let contributors = super::super::contributors_of(&input.bodies);
        let sigma = super::super::initial_sigma(&contributors, &[]);
        let layout = Layout::with_response(0, 0, contributors.len(), 0);
        let family_theta = input
            .families
            .iter()
            .map(|family| {
                let look = data
                    .truth(&family.target.family)
                    .expect("synthetic truth look");
                (family.target.family.clone(), fit::look_theta(&layout, look))
            })
            .collect();
        let family_lambdas = input
            .families
            .iter()
            .map(|family| {
                (
                    family.target.family.clone(),
                    StageLambdas {
                        tone: 0.5,
                        tint: 0.5,
                        grl: 0.1,
                        residual: 0.1,
                        response_tone: 0.5,
                        response_tint: 0.5,
                        response_chroma: 0.5,
                        response_hue: 0.5,
                        response_lightness: 0.5,
                        response_wb: 0.5,
                    },
                )
            })
            .collect();
        let component = ComponentProblem::build(
            &input,
            &[0, 1, 2],
            &state_indices,
            &body_states,
            &realization_states,
            &family_theta,
            &family_lambdas,
            &std::collections::BTreeMap::new(),
            &gauges[0],
            &designated,
            &sigma,
            &contributors,
            &HierOptions::default(),
        )
        .expect("component problem");
        let theta = component.theta().to_vec();
        (component, theta)
    }

    fn direction(dim: usize) -> Vec<f64> {
        (0..dim)
            .map(|index| match index % 5 {
                0 => 1.0,
                1 => -0.5,
                2 => 0.25,
                3 => 0.125,
                _ => -0.0625,
            })
            .collect()
    }

    fn shifted(theta: &[f64], step: f64, direction: &[f64]) -> Vec<f64> {
        theta
            .iter()
            .zip(direction)
            .map(|(value, direction)| value + step * direction)
            .collect()
    }

    #[test]
    fn bounded_cache_preserves_fixed_state_products_and_freezes_parameters() {
        for samples_per_image in [4, 16] {
            let (mut component, theta) = fixture_with_rows(samples_per_image);
            let sigma = component.sigma.clone();
            let reference = component
                .linearize_retained(&theta)
                .expect("retained reference");
            let mut clip_direction = vec![0.0; theta.len()];
            clip_direction[component.realizations[0].clip] = 1.0;
            let directions = [
                direction(theta.len()),
                (0..theta.len())
                    .map(|index| ((index * 37 % 101) as f64 - 50.0) / 64.0)
                    .collect(),
                clip_direction,
            ];
            let bits = |values: &[f64]| {
                values
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>()
            };
            let products = |linear: &ComponentLinearization, direction: &[f64]| {
                let mut metric = vec![0.0; direction.len()];
                let mut positive = vec![0.0; direction.len()];
                let mut exact = vec![0.0; direction.len()];
                let mut raw_direction = vec![0.0; linear.raw_len];
                let mut raw_out = vec![0.0; linear.raw_len];
                let mut scratch = crate::predict::CurvatureScratch::default();
                linear.model.apply_undamped(direction, &mut metric);
                linear.model.apply_positive(direction, &mut positive);
                assert!(linear.apply(
                    direction,
                    &mut exact,
                    &mut raw_direction,
                    &mut raw_out,
                    &mut scratch
                ));
                (bits(&metric), bits(&positive), bits(&exact))
            };
            let expected: Vec<_> = directions
                .iter()
                .map(|direction| products(&reference, direction))
                .collect();
            for budget in [0, 1, 256 * 1024, 64 * 1024 * 1024] {
                let linear = component
                    .linearize_with_cache(&theta, budget)
                    .expect("bounded model");
                let before = linear.derivative_stats().expect("cache stats");
                assert!(before.cache_bytes <= budget);
                assert_eq!(linear.cost.to_bits(), reference.cost.to_bits());
                assert_eq!(bits(&linear.model.rhs), bits(&reference.model.rhs));
                assert_eq!(
                    linear
                        .pairs
                        .iter()
                        .map(|pairs| pairs
                            .iter()
                            .map(|(weight, squared)| (weight.to_bits(), squared.to_bits()))
                            .collect::<Vec<_>>())
                        .collect::<Vec<_>>(),
                    reference
                        .pairs
                        .iter()
                        .map(|pairs| pairs
                            .iter()
                            .map(|(weight, squared)| (weight.to_bits(), squared.to_bits()))
                            .collect::<Vec<_>>())
                        .collect::<Vec<_>>(),
                );
                assert_eq!(before.assembly_curvature_rows, before.native_rows);
                if budget <= 1 {
                    assert_eq!(before.cached_rows, 0);
                } else if budget == 256 * 1024 {
                    assert!(before.cached_rows > 0 && before.cached_rows < before.native_rows);
                } else {
                    assert_eq!(before.cached_rows, before.native_rows);
                }
                for (direction, expected) in directions.iter().zip(&expected) {
                    assert_eq!(&products(&linear, direction), expected, "budget {budget}");
                }
                let after = linear.derivative_stats().expect("cache stats");
                let uncached = (before.native_rows - before.cached_rows) as u64;
                assert_eq!(
                    after.regenerated_linear_rows,
                    4 * directions.len() as u64 * uncached
                );
                assert_eq!(
                    after.regenerated_curvature_rows,
                    directions.len() as u64 * uncached
                );
                assert_eq!(after.failed_visits, 0);
                component.set_theta(shifted(&theta, 1e-4, &directions[0]));
                component.set_sigma(&sigma.iter().map(|value| value + 0.3).collect::<Vec<_>>());
                for (direction, expected) in directions.iter().zip(&expected) {
                    assert_eq!(
                        &products(&linear, direction),
                        expected,
                        "frozen budget {budget}"
                    );
                }
                component.set_theta(theta.clone());
                component.set_sigma(&sigma);
            }
        }
    }

    #[test]
    fn component_gradient_matches_central_differences() {
        let (component, theta) = fixture();
        let linear = component.linearize().expect("linearization");
        let gradient: Vec<f64> = linear.model.rhs.iter().map(|value| -*value).collect();
        let direction = direction(theta.len());
        let step = 1e-6;
        let plus = component
            .objective(&shifted(&theta, step, &direction))
            .expect("plus objective");
        let minus = component
            .objective(&shifted(&theta, -step, &direction))
            .expect("minus objective");
        let numeric = (plus - minus) / (2.0 * step);
        let analytic: f64 = gradient
            .iter()
            .zip(&direction)
            .map(|(gradient, direction)| gradient * direction)
            .sum();
        let scale = numeric.abs().max(analytic.abs()).max(1.0);
        assert!(
            (numeric - analytic).abs() / scale < 1e-5,
            "directional derivative {numeric:.12e} vs {analytic:.12e}"
        );
        for index in (0..theta.len()).step_by(389) {
            let mut unit = vec![0.0; theta.len()];
            unit[index] = 1.0;
            let plus = component
                .objective(&shifted(&theta, step, &unit))
                .expect("plus objective");
            let minus = component
                .objective(&shifted(&theta, -step, &unit))
                .expect("minus objective");
            let numeric = (plus - minus) / (2.0 * step);
            let scale = numeric.abs().max(gradient[index].abs()).max(1.0);
            assert!(
                (numeric - gradient[index]).abs() / scale < 1e-4,
                "coordinate {index}: {numeric:.12e} vs {:.12e}",
                gradient[index]
            );
        }
    }

    #[test]
    fn component_curvature_matches_gradient_differences() {
        let (component, theta) = fixture();
        let direction = direction(theta.len());
        let linear = component.linearize().expect("linearization");
        let mut product = vec![0.0; theta.len()];
        let mut raw_direction = vec![0.0; linear.raw_len];
        let mut raw_out = vec![0.0; linear.raw_len];
        let mut scratch = crate::predict::CurvatureScratch::default();
        assert!(linear.apply(
            &direction,
            &mut product,
            &mut raw_direction,
            &mut raw_out,
            &mut scratch
        ));
        let step = 1e-6;
        let plus = component
            .linearize_at(&shifted(&theta, step, &direction))
            .expect("plus linearization");
        let minus = component
            .linearize_at(&shifted(&theta, -step, &direction))
            .expect("minus linearization");
        let mut worst = 0.0_f64;
        for index in 0..theta.len() {
            let numeric = (plus.model.rhs[index] - minus.model.rhs[index]) / (2.0 * step);
            let analytic = -product[index];
            let scale = numeric.abs().max(analytic.abs()).max(1.0);
            worst = worst.max((numeric - analytic).abs() / scale);
        }
        assert!(worst < 1e-4, "curvature mismatch {worst:.3e}");
    }

    #[test]
    fn a_component_step_decreases_the_objective_and_the_certificate_reports_nonstationary() {
        let (component, theta) = fixture();
        for budget in [0, DERIVATIVE_CACHE_BYTES] {
            let linear = component
                .linearize_with_cache(&theta, budget)
                .expect("linearization");
            let initial_cost = linear.cost;
            let mut radius = None;
            let mut positive_radius = None;
            let mut gradient_scale = None;
            let mut cert_warm = None;
            let mut evaluations = 0usize;
            let mut remaining = 1.0e9;
            let mut raw_direction = vec![0.0; linear.raw_len];
            let mut raw_out = vec![0.0; linear.raw_len];
            let mut scratch = crate::predict::CurvatureScratch::default();
            let mut evaluate =
                |candidate: &[f64]| component.objective(candidate).map(|cost| (cost, true));
            let mut full = |direction: &[f64], out: &mut [f64]| {
                linear.apply(
                    direction,
                    out,
                    &mut raw_direction,
                    &mut raw_out,
                    &mut scratch,
                )
            };
            let outcome = crate::fit::component_attempts(
                &linear.model,
                &theta,
                initial_cost,
                &mut radius,
                &mut positive_radius,
                &mut gradient_scale,
                &mut cert_warm,
                &mut evaluations,
                &mut remaining,
                component.samples(),
                1.0e9,
                crate::fit::JointSolve::new(&linear.model, 0.0)
                    .ok()
                    .as_ref(),
                &mut evaluate,
                &mut full,
            );
            match outcome {
                crate::fit::ComponentStepOutcome::Accepted { theta, .. } => {
                    let next = component.linearize_at(&theta).expect("next linearization");
                    assert!(next.cost < initial_cost, "{} vs {initial_cost}", next.cost);
                    let solve = crate::fit::JointSolve::new(&next.model, 0.0).expect("factor");
                    let report = crate::fit::certified_bound(
                        &next.model,
                        &solve,
                        &mut None,
                        crate::types::CertificateOrigin::FinalStage,
                    );
                    assert!(
                        !report.certificate.is_certified_stationary(),
                        "one step certified from a non-stationary state"
                    );
                }
                other => panic!("no accepted component step: {other:?}"),
            }
        }
    }

    #[test]
    fn joint_preconditioner_groups_use_the_gauss_newton_metric() {
        let (component, _theta) = fixture();
        let linear = component.linearize().expect("linearization");
        let choices = crate::fit::JointSolve::group_choices(&linear.model).expect("preconditioner");
        assert!(
            !choices.is_empty(),
            "the component has no preconditioner groups"
        );
        for choice in &choices {
            assert_eq!(
                choice.choice,
                crate::fit::PreconditionerChoice::Reduced,
                "group {}+{} fell back to {}",
                choice.start,
                choice.width,
                choice.choice.label()
            );
        }
    }

    #[test]
    fn gauge_prior_value_gradient_and_curvature_match_differences() {
        let gauge = GaugePrior {
            delta: vec![
                [0, 1, 2, 3, 4, 5],
                [6, 7, 8, 9, 10, 11],
                [12, 13, 14, 15, 16, 17],
            ],
            weights: vec![0.5, 0.3, 0.2],
            precision: 3.5,
        };
        let theta: Vec<f64> = (0..18).map(|index| 0.01 * (index as f64) - 0.05).collect();
        let (value, gradient, curvature) = gauge.terms(&theta);
        let expected = 0.5
            * gauge.precision
            * (0..6)
                .map(|slot| {
                    let mean: f64 = gauge
                        .delta
                        .iter()
                        .zip(&gauge.weights)
                        .map(|(body, weight)| weight * theta[body[slot]])
                        .sum();
                    mean * mean
                })
                .sum::<f64>();
        assert!((value - expected).abs() <= 1e-12 * expected.abs().max(1.0));
        let step = 1e-6;
        for (joint, term) in &gradient {
            let mut plus = theta.clone();
            plus[*joint] += step;
            let mut minus = theta.clone();
            minus[*joint] -= step;
            let numeric = (gauge.terms(&plus).0 - gauge.terms(&minus).0) / (2.0 * step);
            let scale = numeric.abs().max(term.abs()).max(1.0);
            assert!(
                (numeric - term).abs() / scale < 1e-8,
                "gauge gradient at {joint}: {numeric:.12e} vs {term:.12e}"
            );
        }
        for joint in 0..18 {
            let mut plus = theta.clone();
            plus[joint] += step;
            let mut minus = theta.clone();
            minus[joint] -= step;
            let plus_gradient = gauge.terms(&plus).1;
            let minus_gradient = gauge.terms(&minus).1;
            for (row, _) in &gradient {
                let numeric = (plus_gradient
                    .iter()
                    .find(|(joint, _)| joint == row)
                    .map_or(0.0, |(_, value)| *value)
                    - minus_gradient
                        .iter()
                        .find(|(joint, _)| joint == row)
                        .map_or(0.0, |(_, value)| *value))
                    / (2.0 * step);
                let analytic: f64 = curvature
                    .iter()
                    .filter(|(left, right, _)| *left == *row && *right == joint)
                    .map(|(_, _, value)| *value)
                    .sum();
                let scale = numeric.abs().max(analytic.abs()).max(1.0);
                assert!(
                    (numeric - analytic).abs() / scale < 1e-6,
                    "gauge curvature ({row},{joint}): {numeric:.12e} vs {analytic:.12e}"
                );
            }
        }
    }
}

#[cfg(all(test, feature = "synth"))]
mod cross_tests {
    use super::*;
    use crate::synth::{MultiBodyConfig, multi_body};

    fn one_body() -> (
        HierInput,
        ComponentProblem,
        Vec<f64>,
        Vec<BodyState>,
        Vec<RealizationState>,
    ) {
        let data = multi_body(&MultiBodyConfig {
            seed: 0x51e2_0031,
            bodies: 1,
            images_per_body: 2,
            samples_per_image: 16,
            noise_ucs: 0.35,
            exposure_modes: 2,
            wb_modes: 2,
            firmware: 1,
            ..MultiBodyConfig::default()
        });
        let input = data.body_data();
        let state_indices = super::super::state_indices(&input.bodies);
        let body_states: Vec<BodyState> = input.bodies.iter().map(BodyState::initial).collect();
        let realization_states: Vec<RealizationState> = input
            .bodies
            .iter()
            .flat_map(|body| {
                body.realizations
                    .iter()
                    .map(|realization| RealizationState::initial(realization, 0.03))
            })
            .collect();
        let contributors = super::super::contributors_of(&input.bodies);
        let sigma = super::super::initial_sigma(&contributors, &[]);
        let layout = Layout::with_response(0, 0, contributors.len(), 0);
        let family_theta = input
            .families
            .iter()
            .map(|family| {
                let look = data
                    .truth(&family.target.family)
                    .expect("synthetic truth look");
                (family.target.family.clone(), fit::look_theta(&layout, look))
            })
            .collect();
        let family_lambdas = input
            .families
            .iter()
            .map(|family| {
                (
                    family.target.family.clone(),
                    StageLambdas {
                        tone: 0.5,
                        tint: 0.5,
                        grl: 0.1,
                        residual: 0.1,
                        response_tone: 0.5,
                        response_tint: 0.5,
                        response_chroma: 0.5,
                        response_hue: 0.5,
                        response_lightness: 0.5,
                        response_wb: 0.5,
                    },
                )
            })
            .collect();
        let gauge = ComponentGauge {
            designated: looklab_body::BodyId::new(input.bodies[0].id.as_str()).expect("body id"),
            exposure_mode: ExposureModeId(0),
            wb_mode: WbModeClass(0),
            anchored_delta: true,
        };
        let component = ComponentProblem::build(
            &input,
            &[0],
            &state_indices,
            &body_states,
            &realization_states,
            &family_theta,
            &family_lambdas,
            &std::collections::BTreeMap::new(),
            &gauge,
            &[true],
            &sigma,
            &contributors,
            &HierOptions::default(),
        )
        .expect("component problem");
        let theta = component.theta().to_vec();
        (input, component, theta, body_states, realization_states)
    }

    #[test]
    fn look_penalty_entries_match_the_single_body_penalty() {
        let (_input, component, theta, _bodies, _realizations) = one_body();
        let family = &component.families[0];
        let layout = &family.layout;
        let mut local = vec![0.0_f64; layout.total];
        for (position, &coord) in family.look_coords.iter().enumerate() {
            local[coord] = theta[family.start + position];
        }
        let (identity, smoothness) = look_prior(family);
        let problem = &component.realizations[0].problem;
        let kinds: [(crate::layout::BlockKind, Vec<usize>); 5] = [
            (crate::layout::BlockKind::Tone, {
                let mut params = vec![layout.tone_c0];
                params.extend(layout.tone_beta.clone());
                params
            }),
            (crate::layout::BlockKind::Tint, {
                let mut params: Vec<usize> = layout.tint_a.clone().collect();
                params.extend(layout.tint_b.clone());
                params
            }),
            (crate::layout::BlockKind::G, layout.g.clone().collect()),
            (crate::layout::BlockKind::R, layout.r.clone().collect()),
            (
                crate::layout::BlockKind::Lambda,
                layout.lambda.clone().collect(),
            ),
        ];
        for (kind, params) in kinds {
            let lambda = match kind {
                crate::layout::BlockKind::Tone => family.lambdas.tone,
                crate::layout::BlockKind::Tint => family.lambdas.tint,
                _ => family.lambdas.grl,
            };
            let block = crate::problem::BlockAcc::new(kind, params.clone(), layout.total);
            let penalty = fit::block_penalty(problem, &block);
            let expected = lambda * fit::penalty_value(&local, &params, &penalty)
                + fit::identity_cost(layout, &block, &local);
            let mut actual = 0.0;
            for (position, &coord) in family.look_coords.iter().enumerate() {
                if params.contains(&coord) {
                    let (weight, mean) = identity[position];
                    let delta = theta[family.start + position] - mean;
                    actual += 0.5 * weight * delta * delta;
                }
            }
            for &(row, column, value) in &smoothness {
                if params.contains(&row) && params.contains(&column) {
                    actual += 0.5
                        * value
                        * theta[family.look_joint[row] as usize]
                        * theta[family.look_joint[column] as usize];
                }
            }
            let _scale = expected.abs().max(actual.abs()).max(1.0);
            assert!(
                (expected - actual).abs() / _scale < 1e-12,
                "{kind:?}: {expected:.12e} vs {actual:.12e}"
            );
        }
    }

    #[test]
    fn component_cost_matches_body_pass_and_look_prior() {
        let (input, component, theta, body_states, realization_states) = one_body();
        let family = &component.families[0];
        let mut local = vec![0.0_f64; family.layout.total];
        for (position, &coord) in family.look_coords.iter().enumerate() {
            local[coord] = theta[family.start + position];
        }
        let look = family.layout.look(&local);
        let mut look_map = std::collections::BTreeMap::new();
        look_map.insert(family.id.clone(), look);
        let state_indices = super::super::state_indices(&input.bodies);
        let contributors = super::super::contributors_of(&input.bodies);
        let sigma = super::super::initial_sigma(&contributors, &[]);
        let gauge = ComponentGauge {
            designated: looklab_body::BodyId::new(input.bodies[0].id.as_str()).expect("body id"),
            exposure_mode: ExposureModeId(0),
            wb_mode: WbModeClass(0),
            anchored_delta: true,
        };
        let precision = input.bodies[0]
            .transform
            .covariance()
            .precision()
            .expect("precision");
        let mut body_state = body_states[0].clone();
        let mut states = realization_states.clone();
        let objective = super::super::build_body_objective(
            &input.bodies[0],
            &state_indices[0],
            &mut states,
            &mut body_state,
            &gauge,
            true,
            true,
            &HierOptions::default(),
            false,
            false,
        )
        .expect("body objective");
        let passes = super::super::body_pass_objective(
            &objective,
            &input.bodies[0],
            &body_state,
            |index| &states[index],
            &look_map,
            &std::collections::BTreeMap::new(),
            &sigma,
            &contributors,
            &HierOptions::default(),
            &precision,
            false,
            None,
        )
        .expect("body pass");
        let body_cost: f64 = passes.iter().map(|pass| pass.cost).sum();
        let (identity, smoothness) = look_prior(family);
        let mut look_cost = 0.0;
        for (position, _) in family.look_coords.iter().enumerate() {
            let (weight, mean) = identity[position];
            let delta = theta[family.start + position] - mean;
            look_cost += 0.5 * weight * delta * delta;
        }
        for &(row, column, value) in &smoothness {
            look_cost += 0.5
                * value
                * theta[family.look_joint[row] as usize]
                * theta[family.look_joint[column] as usize];
        }
        let component_cost = component.linearize().expect("linearization").cost;
        let scale = component_cost.abs().max(body_cost.abs()).max(1.0);
        assert!(
            (component_cost - look_cost - body_cost).abs() / scale < 1e-9,
            "component {component_cost:.12e} look {look_cost:.12e} body {body_cost:.12e}"
        );
    }
}
