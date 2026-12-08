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
use crate::observation::{PositiveObserved, SigmaSample};
use crate::predict::{ColumnMap, ImageCtx, Jac, ToneClamp, evaluate_sample};
use crate::problem::Problem;
use crate::row_cache::{DERIVATIVE_CACHE_BYTES, DerivativeBudget, RowCache};
use crate::types::{FitStage, ImageIntent, StageLambdas};

mod cached_row;
mod row_groups;
mod row_source;

use super::scoped::{
    CalibrationCoordinate, CalibrationJointCovariance, CaptureAxis, DeltaAxis, WbAxis,
};
use super::{
    BodyState, ComponentGauge, ExposureModeId, FamilyFirmwareId, FirmwareId, HierImage, HierInput,
    HierOptions, RealizationState, WbModeClass, contributor_index, firmware_look,
};

struct CalibrationBodyColumns {
    delta: [usize; 6],
    xi: Vec<(ExposureModeId, usize)>,
    omega: Vec<(WbModeClass, WbAxis, usize)>,
}

struct CalibrationDerivativeColumns {
    bodies: Vec<CalibrationBodyColumns>,
    captures: Vec<Option<[usize; 3]>>,
}

/// Prior stiffness, relative to the coordinate's curvature scale, that holds a coordinate
/// on its bound in the factorization the certificate and the preconditioner use.
const HOLD_STIFFNESS: f64 = 1e12;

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
    firmware: Vec<(FamilyFirmwareId, [usize; 2])>,
    firmware_prior_sd: [f64; 2],
}

enum BodyBlock {
    Free(BodyCoordinates),
    Fixed(BodyState),
}

struct BodyCoordinates {
    delta: [usize; 6],
    xi: Vec<(ExposureModeId, usize)>,
    omega: Vec<(WbModeClass, [usize; 2])>,
}

struct BodyAnchor {
    transform: looklab_body::InputTransform,
    charts: Vec<looklab_body::ChartSession>,
    nominal_mode_offsets:
        std::collections::BTreeMap<ExposureModeId, looklab_schema::NominalExposureOffset>,
}

struct RealizationBlock {
    body: usize,
    family: usize,
    state_index: usize,
    firmware_keys: Vec<FamilyFirmwareId>,
    firmware_reference: Option<FirmwareId>,
    problem: Problem,
    /// Active native images, parallel to `problem.images`.
    tags: Vec<HierImage>,
    active: Vec<usize>,
    clip: usize,
    response: Vec<usize>,
    /// Per response coordinate, the joint `β_k` its tone feature moves. Such a coordinate
    /// holds the realized increment `s = β_k + D`, box-bounded at `s ≥ 0` (docs/02 §4.1).
    response_beta: Vec<Option<usize>>,
    /// Control response the `response` coordinates parameterize.
    template: Option<looklab_model::realization::ControlResponseModel>,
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
    body_data: Vec<BodyAnchor>,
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
    /// Ascending joint indices of the free realization clip coordinates.
    clip_joints: Vec<usize>,
    /// Box bound of each joint coordinate: the realization clips and the family tone
    /// increments.
    joint_bounds: Vec<Option<crate::layout::Bound>>,
    exposure_constraints: Vec<ExposureConstraint>,
    captures: Vec<CaptureBlock>,
}

#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct ExposureConstraint {
    pub(crate) row: Vec<(usize, f64)>,
    pub(crate) target: f64,
    pub(crate) total_weight: f64,
}

pub(crate) struct CaptureBlock {
    pub(crate) id: Option<crate::CaptureId>,
    pub(crate) slots: [usize; 3],
    pub(crate) hint: f64,
    pub(crate) pin: Option<crate::CaptureNuisance>,
    pub(crate) exposure_offset: f64,
    pub(crate) aliases: Vec<CaptureAlias>,
}

pub(crate) struct CaptureAlias {
    pub(crate) slots: [usize; 3],
    pub(crate) exposure_offset: f64,
}

pub(super) struct ComponentProblem {
    definition: Arc<ComponentDefinition>,
    sigma: Vec<f64>,
    theta: Vec<f64>,
    cache_budget: std::sync::LazyLock<Arc<DerivativeBudget>>,
}

#[derive(serde::Serialize)]
pub(super) struct FamilyEndpointState<'a> {
    pub(super) id: &'a LookId,
    pub(super) lambdas: StageLambdas,
    pub(super) residual_free: &'a [bool],
    pub(super) layout: crate::fit::endpoint::LayoutIdentity,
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
    /// `(raw D column, joint β_k)`: `D = s − β_k` for a response coordinate held as `s`.
    pub(super) negated_raw: Vec<(u32, u32)>,
}

/// `(joint column, ∂p/∂θ, Jᵀr, ∂axis/∂θ)` of one retained column.
type Mapped = (u32, [f64; 3], f64, [f64; DOMAIN_AXES]);

/// `weight · P_gn` of one sample.
type PenaltyGn = [[f64; DOMAIN_AXES]; DOMAIN_AXES];

/// Receives each retained row, its curvature and, from concurrent evaluation, its
/// preconditioner-group contributions.
type RowVisitor<'a> =
    dyn FnMut(JointRow, Option<RowCurvature>, Option<row_groups::GroupContributions>) + 'a;

/// Owned summary of one canonical native sample. The visit passes the borrowed
/// mapped-column scratch and penalty Gauss-Newton matrix alongside it.
struct NativeRow {
    image: u32,
    cluster: usize,
    /// Student-t contribution `w·α`; the retained row's weight.
    weight: f64,
    /// `−2(ν+3)/q²` times the sample weight.
    robust: f64,
    observed: PositiveObserved,
    /// Native sample weight before the Student-t contribution.
    sample_weight: f64,
    squared: f64,
    contributor: usize,
    variance: f64,
    /// Slab term value and σ sample; `None` for a point observation.
    slab: Option<(f64, crate::observation::SlabSigma)>,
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
    observed: PositiveObserved,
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
        observed,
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
            retained_row(
                mapped,
                self.image,
                self.weight,
                self.robust,
                self.observed,
                penalty_gn,
            ),
            self.curvature,
        )
    }

    fn into_evaluated(self, mapped: &[Mapped], penalty_gn: &PenaltyGn) -> EvaluatedRow {
        EvaluatedRow {
            row: retained_row(
                mapped,
                self.image,
                self.weight,
                self.robust,
                self.observed,
                penalty_gn,
            ),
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
    pub(super) fn sample_count(&self) -> usize {
        self.definition.sample_count()
    }

    /// Width of the raw per-sample derivative buffer.
    pub(super) fn raw_len(&self) -> usize {
        self.definition.raw_len
    }

    /// Regenerates a canonical suffix and stops at the first callback failure. Concurrent
    /// regeneration hands rows to `visitor` in the same order.
    pub(super) fn try_visit_from(
        &self,
        start: usize,
        curvature: bool,
        visitor: &mut dyn FnMut(EvaluatedRow) -> Option<()>,
    ) -> Option<()> {
        let definition = &*self.definition;
        let rows = start..self.sample_count();
        if self.concurrent(rows.len()) {
            let produce = |range: core::ops::Range<usize>| {
                let mut evaluated = Vec::with_capacity(range.len());
                let complete = definition
                    .visit_native(
                        &self.theta,
                        &self.sigma,
                        range,
                        curvature,
                        &mut |m, p, r| {
                            evaluated.push(r.into_evaluated(m, p));
                            Some(())
                        },
                    )
                    .is_some();
                (evaluated, complete)
            };
            return super::concurrency::ordered_chunks(
                definition.options.threads,
                rows,
                &produce,
                &mut |(evaluated, complete)| {
                    for row in evaluated {
                        visitor(row)?;
                    }
                    complete.then_some(())
                },
            );
        }
        definition.visit_native(
            &self.theta,
            &self.sigma,
            rows,
            curvature,
            &mut |mapped, penalty_gn, row| visitor(row.into_evaluated(mapped, penalty_gn)),
        )
    }

    /// Whether a regeneration of `rows` rows runs on worker threads.
    pub(super) fn concurrent(&self, rows: usize) -> bool {
        super::concurrency::concurrent_rows(self.definition.options.threads, rows)
    }

    /// Regenerates rows from `start` and maps each with `map` on worker threads, each chunk with
    /// its own `scratch()`, then hands the results to `visitor` in row order. `map` returning
    /// `None` fails the visit at that row. Callers check [`Self::concurrent`] first.
    pub(super) fn try_map_from<S, T: Send>(
        &self,
        start: usize,
        curvature: bool,
        scratch: &(dyn Fn() -> S + Sync),
        map: &(dyn Fn(&mut S, EvaluatedRow) -> Option<T> + Sync),
        visitor: &mut dyn FnMut(T) -> Option<()>,
    ) -> Option<()> {
        let definition = &*self.definition;
        let produce = |range: core::ops::Range<usize>| {
            let mut state = scratch();
            let mut mapped_rows = Vec::with_capacity(range.len());
            let complete = definition
                .visit_native(
                    &self.theta,
                    &self.sigma,
                    range,
                    curvature,
                    &mut |m, p, r| {
                        mapped_rows.push(map(&mut state, r.into_evaluated(m, p))?);
                        Some(())
                    },
                )
                .is_some();
            (mapped_rows, complete)
        };
        super::concurrency::ordered_chunks(
            definition.options.threads,
            start..self.sample_count(),
            &produce,
            &mut |(mapped_rows, complete)| {
                for value in mapped_rows {
                    visitor(value)?;
                }
                complete.then_some(())
            },
        )
    }
}

impl ComponentDefinition {
    fn sample_count(&self) -> usize {
        self.realizations
            .iter()
            .map(|block| block.problem.samples.len())
            .sum()
    }

    /// Core native evaluator: borrows the definition and the `theta`/`sigma`
    /// arrays, reuses one mapped-column scratch buffer, and hands each evaluated
    /// sample in canonical `rows` to `visitor` without retaining a row. Whole
    /// realizations outside `rows` are skipped before any look or image context
    /// is built.
    fn visit_native<F>(
        &self,
        theta: &[f64],
        sigma: &[f64],
        rows: core::ops::Range<usize>,
        curvature: bool,
        visitor: &mut F,
    ) -> Option<()>
    where
        F: FnMut(&[Mapped], &PenaltyGn, NativeRow) -> Option<()>,
    {
        self.visit_native_with_calibration(theta, sigma, rows, curvature, None, visitor)
    }

    fn visit_native_with_calibration<F>(
        &self,
        theta: &[f64],
        sigma: &[f64],
        rows: core::ops::Range<usize>,
        curvature: bool,
        calibration_columns: Option<&CalibrationDerivativeColumns>,
        visitor: &mut F,
    ) -> Option<()>
    where
        F: FnMut(&[Mapped], &PenaltyGn, NativeRow) -> Option<()>,
    {
        let mut base = 0usize;
        let mut cluster_base = 0;
        for block in &self.realizations {
            if base >= rows.end {
                break;
            }
            let count = block.problem.samples.len();
            let local_start = rows.start.saturating_sub(base);
            let local_end = (rows.end - base).min(count);
            if local_start >= local_end {
                base += count;
                cluster_base += block.problem.images.len();
                continue;
            }
            let family = &self.families[block.family];
            let coefficients = response_coefficients(block, theta);
            let (delta, coordinates, fixed) = match &self.bodies[block.body] {
                BodyBlock::Free(body) => (
                    Delta6::new(body.delta.map(|slot| theta[slot])).ok()?,
                    Some(body),
                    None,
                ),
                BodyBlock::Fixed(body) => (body.delta, None, Some(body)),
            };
            let builder = ActiveLookBuilder::new(
                family,
                theta,
                &block.problem,
                &block.firmware_keys,
                &coefficients,
            );
            let mut jac = Jac::default();
            let mut mapped: Vec<Mapped> = Vec::new();
            // The canonical samples are contiguous per image, but `start` may resume
            // inside a realization and a return to an earlier image regenerates it.
            let mut active_position = block.problem.samples[local_start].image as usize;
            let mut current = builder.build(active_position);
            for sample in &block.problem.samples[local_start..local_end] {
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
                let xi_slot = coordinates
                    .and_then(|body| {
                        body.xi
                            .iter()
                            .find(|(mode, _)| *mode == tag.image.exposure_mode)
                    })
                    .map(|(_, slot)| *slot);
                let omega_slots = coordinates
                    .and_then(|body| body.omega.iter().find(|(class, _)| *class == tag.wb_mode))
                    .map(|(_, slots)| *slots);
                let xi = fixed.map_or_else(
                    || xi_slot.map_or(0.0, |slot| theta[slot]),
                    |body| body.xi(tag.image.exposure_mode),
                );
                let omega = fixed.map_or_else(
                    || omega_slots.map_or([0.0; 2], |slots| [theta[slots[0]], theta[slots[1]]]),
                    |body| body.omega(tag.wb_mode),
                );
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
                let pinned_body = calibration_columns.map(|columns| &columns.bodies[block.body]);
                let pinned_capture = calibration_columns
                    .and_then(|columns| columns.captures[block.image_slot[position]]);
                let image_columns = pinned_capture.unwrap_or(block.image[position]);
                let pinned_wb = |axis| {
                    pinned_body.and_then(|body| {
                        body.omega
                            .iter()
                            .find(|(class, channel, _)| *class == tag.wb_mode && *channel == axis)
                            .map(|(_, _, slot)| *slot)
                    })
                };
                let offset = self.column_offset;
                let columns = ColumnMap {
                    mode: None,
                    image: Some(offset + image_columns[0]),
                    wb_r: Some(offset + image_columns[1]),
                    wb_b: Some(offset + image_columns[2]),
                    clip: None,
                    exposure_extra: xi_slot
                        .or_else(|| {
                            pinned_body.and_then(|body| {
                                body.xi
                                    .iter()
                                    .find(|(mode, _)| *mode == tag.image.exposure_mode)
                                    .map(|(_, slot)| *slot)
                            })
                        })
                        .map(|slot| offset + slot),
                    wb_r_extra: omega_slots
                        .map(|slots| slots[0])
                        .or_else(|| pinned_wb(WbAxis::Red))
                        .map(|slot| offset + slot),
                    wb_b_extra: omega_slots
                        .map(|slots| slots[1])
                        .or_else(|| pinned_wb(WbAxis::Blue))
                        .map(|slot| offset + slot),
                    clip_extra: Some(offset + block.clip),
                    delta: pinned_body
                        .map(|body| body.delta.map(|slot| offset + slot))
                        .or_else(|| coordinates.map(|body| body.delta.map(|slot| offset + slot))),
                    second: false,
                    curvature,
                };
                let mut evaluated = evaluate_sample(
                    &active.look,
                    &block.problem.layout,
                    &context,
                    &columns,
                    sample.rgb,
                    theta[block.clip],
                    terms,
                    &sample.target,
                    &mut jac,
                );
                let contributor = contributor_index(&self.contributors, tag.image.contributor);
                let variance = libm::exp(2.0 * sigma[contributor]);
                let weight = sample.weight;
                let nu = self.options.fit.nu;
                let mut observed = PositiveObserved::IDENTITY;
                let slab = match sample.observation.slab() {
                    Some(slab) if evaluated.violation.is_none() => {
                        let row = crate::observation::apply(
                            slab,
                            weight,
                            libm::exp(sigma[contributor]),
                            nu,
                            &mut evaluated,
                            &mut jac,
                            Some(&mut observed),
                        )?;
                        Some(row)
                    }
                    _ => None,
                };
                if slab.is_none() {
                    observed = PositiveObserved::point(evaluated.residual, nu * variance);
                }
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
                let q = nu * variance + squared;
                let (contribution, robust) = match &slab {
                    Some(row) if !evaluated.crossing => (weight, weight * row.robust),
                    Some(_) => (weight, 0.0),
                    None => {
                        let alpha = (nu + 3.0) / (nu * variance + squared);
                        let robust = if !evaluated.crossing && q > 0.0 && q.is_finite() {
                            weight * (-2.0 * (nu + 3.0) / (q * q))
                        } else {
                            0.0
                        };
                        (weight * alpha, robust)
                    }
                };
                let retain_curvature = prediction_curvature.is_some();
                let mut raw_to_joint: Vec<(u32, u32)> = Vec::new();
                let mut firmware_raw: Vec<(u32, u32)> = Vec::new();
                let mut negated_raw: Vec<(u32, u32)> = Vec::new();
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
                    if joint == u32::MAX
                        || (calibration_columns.is_none() && joint as usize >= self.dim)
                    {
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
                // `∂/∂β_k` at fixed `s` is `∂/∂β_k − ∂/∂D` at fixed `D`.
                for (position, beta) in block.response_beta.iter().enumerate() {
                    let Some(beta) = beta.map(|beta| beta as u32) else {
                        continue;
                    };
                    let response = block.response[position] as u32;
                    let Some(source) = mapped.iter().position(|entry| entry.0 == response) else {
                        continue;
                    };
                    let (_, derivative, term, axis) = mapped[source];
                    match mapped.iter().position(|entry| entry.0 == beta) {
                        Some(target) => {
                            let entry = &mut mapped[target];
                            for channel in 0..3 {
                                entry.1[channel] -= derivative[channel];
                            }
                            entry.2 -= term;
                            for (value, delta) in entry.3.iter_mut().zip(axis) {
                                *value -= delta;
                            }
                        }
                        None => mapped.push((
                            beta,
                            derivative.map(|value| -value),
                            -term,
                            axis.map(|value| -value),
                        )),
                    }
                    if retain_curvature {
                        let column = (block.problem.layout.response.start + position) as u32;
                        negated_raw.push((column, beta));
                    }
                }
                if let Some((_, range)) = family
                    .firmware
                    .iter()
                    .find(|(id, _)| id == &block.firmware_keys[position])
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
                        negated_raw,
                    }),
                    None => None,
                };
                visitor(
                    &mapped,
                    &penalty_gn,
                    NativeRow {
                        image: block.image_slot[position] as u32,
                        cluster: cluster_base + position,
                        weight: contribution,
                        robust,
                        observed,
                        sample_weight: weight,
                        squared,
                        contributor,
                        variance,
                        slab: slab.map(|row| (row.value, row.sigma)),
                        penalty_value: penalty_values.value,
                        penalty_gradient,
                        curvature: row_curvature,
                    },
                )?;
            }
            base += count;
            cluster_base += block.problem.images.len();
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
    /// Per-contributor σ-profile samples.
    pub(super) pairs: Vec<Vec<SigmaSample>>,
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
    /// Per-contributor σ-profile samples.
    pub(super) pairs: Vec<Vec<SigmaSample>>,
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
                    for (raw, joint) in &row.negated_raw {
                        raw_direction[*raw as usize] -= direction[*joint as usize];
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
                    for (raw, joint) in &row.negated_raw {
                        out[*joint as usize] -= raw_out[*raw as usize];
                    }
                }
            }
        }
        out.iter().all(|value| value.is_finite())
    }
}

pub(super) enum ResidualFrame<'a> {
    Disabled,
    InputSupport,
    Captured(&'a [super::NativeEndpointResidualMask]),
}

#[derive(Clone, Default)]
pub(super) struct ProbeCalibrationCovariance {
    pub pre: [[f64; 3]; 3],
    pub post: [[f64; 3]; 3],
    pub unavailable: bool,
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
        residual_frame: ResidualFrame<'_>,
    ) -> Option<Self> {
        let mut family_ids: Vec<LookId> = Vec::new();
        for &body_index in members {
            for realization in &input.bodies[body_index].realizations {
                if !realization
                    .images
                    .iter()
                    .any(|tag| tag.image.intent == ImageIntent::Native)
                {
                    continue;
                }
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
        let mut active_counts = Vec::with_capacity(members.len());
        let mut body_data = Vec::new();
        let mut family_problems: Vec<Vec<usize>> = vec![Vec::new(); family_ids.len()];
        for &body_index in members {
            let body = &input.bodies[body_index];
            let body_state = &body_states[body_index];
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
                    .filter(|(_, tag)| super::scoped::has_native_mass(tag, &options.fit))
                    .map(|(index, _)| index)
                    .collect();
                if active.is_empty() {
                    continue;
                }
                active_images += active.len();
                let template =
                    super::evidence_response(realization, state.response.as_ref(), &active);
                let filtered: Vec<crate::types::FitImage> = active
                    .iter()
                    .map(|index| {
                        let image = &realization.images[*index].image;
                        let mut image =
                            image.with_weights(image.stage_weights.body(FitStage::Native));
                        image.exposure_hint = body_state.xi(image.exposure_mode)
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
                let lambdas = family_lambdas
                    .get(&realization.target.family)
                    .copied()
                    .unwrap_or(options.fit.initial_lambdas);
                let response_penalty = response_penalty_entries(&problem, &lambdas);
                family_problems[family].push(realization_blocks.len());
                realization_blocks.push(RealizationBlock {
                    body: active_counts.len(),
                    family,
                    firmware_keys: tags
                        .iter()
                        .map(|tag| realization.firmware_key(&tag.firmware))
                        .collect(),
                    firmware_reference: realization.firmware_reference(options),
                    state_index,
                    problem,
                    tags,
                    active,
                    clip: 0,
                    response: Vec::new(),
                    response_beta: Vec::new(),
                    template: template.clone(),
                    image: Vec::new(),
                    image_slot: Vec::new(),
                    response_penalty,
                });
            }
            active_counts.push(active_images);
            if !options.body_pin.fixed() {
                body_data.push(BodyAnchor {
                    transform: body.transform.clone(),
                    charts: body.charts.clone(),
                    nominal_mode_offsets: body
                        .realizations
                        .iter()
                        .flat_map(|realization| &realization.images)
                        .map(|tag| (tag.image.exposure_mode, tag.image.nominal_mode_offset))
                        .collect(),
                });
            }
        }
        if realization_blocks.is_empty() {
            return None;
        }

        let residual_free: Vec<Vec<bool>> = match residual_frame {
            ResidualFrame::Disabled => vec![vec![false; RESIDUAL_COEFS]; family_ids.len()],
            ResidualFrame::InputSupport => {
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
                residual_free
            }
            ResidualFrame::Captured(masks) => {
                let mut residual_free = Vec::with_capacity(family_ids.len());
                for id in &family_ids {
                    let target = &input
                        .families
                        .iter()
                        .find(|family| &family.target.family == id)?
                        .target;
                    let mut matching = masks.iter().filter(|mask| &mask.target == target);
                    let mask = matching.next()?;
                    if matching.next().is_some()
                        || mask.residual_free.len() != RESIDUAL_COEFS
                        || family_lambdas.get(id) != Some(&mask.lambdas)
                    {
                        return None;
                    }
                    residual_free.push(mask.residual_free.clone());
                }
                residual_free
            }
        };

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
            let firmware_ids: std::collections::BTreeSet<_> = family_problems[family]
                .iter()
                .flat_map(|&block_index| {
                    let block = &realization_blocks[block_index];
                    block
                        .firmware_keys
                        .iter()
                        .filter(|key| {
                            block
                                .firmware_reference
                                .as_ref()
                                .is_some_and(|reference| reference != &key.firmware)
                        })
                        .cloned()
                })
                .collect();
            let firmware: Vec<(FamilyFirmwareId, [usize; 2])> = firmware_ids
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
            if options.body_pin.fixed() {
                bodies.push(BodyBlock::Fixed(body_states[body_index].clone()));
                continue;
            }
            let mut delta = [0usize; 6];
            for slot in &mut delta {
                *slot = next;
                next += 1;
            }
            let mut xi = Vec::new();
            let mut omega = Vec::new();
            let is_designated = designated.get(body_index).copied().unwrap_or(false);
            for mode in unique_modes(&realization_blocks, local_body) {
                if super::reference_exposure(
                    &input.bodies[body_index].id,
                    mode,
                    gauge,
                    is_designated,
                    options,
                ) {
                    continue;
                }
                xi.push((mode, next));
                next += 1;
            }
            for class in unique_wb_modes(&realization_blocks, local_body) {
                if super::reference_wb(
                    &input.bodies[body_index].id,
                    class,
                    gauge,
                    is_designated,
                    options,
                ) {
                    continue;
                }
                omega.push((class, [next, next + 1]));
                next += 2;
            }
            bodies.push(BodyBlock::Free(BodyCoordinates { delta, xi, omega }));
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
            let family = &families[block.family];
            block.response_beta = block
                .problem
                .parameter_ids
                .iter()
                .map(|id| {
                    if id.component != looklab_model::realization::ResponseComponent::Tone {
                        return None;
                    }
                    let beta = looklab_model::realization::tone_feature(id.feature).beta?;
                    let joint = family.look_joint[family.layout.tone_beta.start + beta];
                    (joint != u32::MAX).then_some(joint as usize)
                })
                .collect();
        }
        let clip_joints: Vec<usize> = realization_blocks.iter().map(|block| block.clip).collect();
        let image_start = next;
        let mut captures = Vec::<CaptureBlock>::new();
        let mut by_id = std::collections::BTreeMap::new();
        for block in &mut realization_blocks {
            for tag in &block.tags {
                let id = tag.image.capture_id;
                let key = tag.image.capture_key();
                let slot = key
                    .and_then(|key| by_id.get(&key).copied())
                    .unwrap_or_else(|| {
                        let slot = captures.len();
                        let slots = [next, next + 1, next + 2];
                        next += 3;
                        let pin = id.and_then(|id| {
                            options
                                .pinned_captures
                                .iter()
                                .find(|pin| pin.id == id)
                                .copied()
                        });
                        captures.push(CaptureBlock {
                            id,
                            slots,
                            hint: tag.image.exposure_hint.clamp(-8.0, 8.0),
                            pin,
                            exposure_offset: 0.0,
                            aliases: Vec::new(),
                        });
                        if let Some(key) = key {
                            by_id.insert(key, slot);
                        }
                        slot
                    });
                block.image.push(captures[slot].slots);
                block.image_slot.push(slot);
            }
        }
        let exposure_constraints =
            exposure_constraints(&realization_blocks, &bodies, families.len(), &captures);
        let dim = next;
        let mut joint_bounds = vec![None; dim];
        for &clip in &clip_joints {
            joint_bounds[clip] = Some(crate::layout::Bound {
                lower: crate::layout::CLIP_K_MIN,
                upper: crate::layout::CLIP_K_MAX,
            });
        }
        for family in &families {
            for local in family.layout.tone_beta.clone() {
                let joint = family.look_joint[local];
                if joint != u32::MAX {
                    joint_bounds[joint as usize] = family.layout.bound(local);
                }
            }
        }
        for block in &realization_blocks {
            for (slot, beta) in block.response.iter().zip(&block.response_beta) {
                if beta.is_some() {
                    joint_bounds[*slot] = Some(crate::layout::Bound {
                        lower: 0.0,
                        upper: f64::INFINITY,
                    });
                }
            }
        }

        let anchored =
            gauge.anchored_delta || members.iter().any(|index| input.bodies[*index].anchored());
        let gauge = if anchored || options.body_pin.fixed() {
            None
        } else {
            let total: f64 = active_counts.iter().map(|count| *count as f64).sum();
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
                    delta: bodies
                        .iter()
                        .filter_map(|body| match body {
                            BodyBlock::Free(body) => Some(body.delta),
                            BodyBlock::Fixed(_) => None,
                        })
                        .collect(),
                    weights: active_counts
                        .iter()
                        .map(|count| *count as f64 / total)
                        .collect(),
                    precision,
                })
            }
        };

        let column_offset = dim.max(max_problem_total);
        let raw_len = column_offset + dim;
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
                clip_joints,
                joint_bounds,
                exposure_constraints,
                captures,
            }),
            sigma: sigma.to_vec(),
            theta: Vec::new(),
            cache_budget: std::sync::LazyLock::new(|| {
                Arc::new(DerivativeBudget::new(DERIVATIVE_CACHE_BYTES))
            }),
        };
        problem.seed_theta(family_theta, body_states, realization_states, firmware);
        let projector =
            crate::fit::ExposureGauge::new(problem.exposure_rows(), problem.dim).ok()?;
        let mut origin = vec![0.0; problem.dim];
        for capture in &problem.definition.captures {
            let values = capture.pin.map_or([capture.hint, 0.0, 0.0], |pin| {
                [pin.exposure, pin.wb_log_r, pin.wb_log_b]
            });
            for (slot, value) in capture.slots.into_iter().zip(values) {
                origin[slot] = value;
                problem.theta[slot] -= value;
            }
        }
        projector.project(&mut problem.theta);
        for (value, offset) in problem.theta.iter_mut().zip(origin) {
            *value += offset;
        }
        Some(problem)
    }

    /// Freezes the current definition at `theta` and the problem's `sigma`.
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
                let offset = firmware.get(firmware_id).copied().unwrap_or([0.0; 2]);
                theta[range[0]] = offset[0];
                theta[range[1]] = offset[1];
            }
        }
        for (local_body, block) in self.bodies.iter().enumerate() {
            let BodyBlock::Free(block) = block else {
                continue;
            };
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
            for ((slot, id), beta) in block
                .response
                .iter()
                .zip(&block.problem.parameter_ids)
                .zip(&block.response_beta)
            {
                let value = block
                    .template
                    .as_ref()
                    .map_or(0.0, |model| crate::fit::model_value(model, id));
                // A warm start's clamped realized increment enters at its bound.
                theta[*slot] = beta.map_or(value, |beta| (theta[beta] + value).max(0.0));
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
            .map(|block| block.problem.samples.len())
            .sum()
    }

    pub(super) fn clip_joints(&self) -> &[usize] {
        &self.definition.clip_joints
    }

    pub(super) fn joint_bounds(&self) -> &[Option<crate::layout::Bound>] {
        &self.definition.joint_bounds
    }

    /// Holds every coordinate whose gradient pushes it against its bound: its gradient is
    /// zeroed and its prior curvature and floor gain [`HOLD_STIFFNESS`] times its curvature
    /// scale. The step solves mask held coordinates out exactly; the certificate acts on the
    /// free coordinates to `O(1/HOLD_STIFFNESS)`.
    fn hold_active_bounds(&self, theta: &[f64], sweep: &mut Sweep) {
        for (index, bound) in self.definition.joint_bounds.iter().enumerate() {
            let Some(bound) = bound else {
                continue;
            };
            if !bound.binds(theta[index], -sweep.rhs[index]) {
                continue;
            }
            let scale =
                sweep.fixed[index] + sweep.penalty_diagonal[index] + sweep.data_diagonal[index];
            let stiffness = HOLD_STIFFNESS * scale.max(1.0);
            sweep.rhs[index] = 0.0;
            sweep.fixed[index] += stiffness;
            sweep.floor[index] += stiffness;
        }
    }

    pub(super) fn family_ids(&self) -> impl ExactSizeIterator<Item = &LookId> {
        self.families.iter().map(|family| &family.id)
    }

    pub(super) fn uncertainty_inverse(
        &self,
        linear: &ComponentLinearization,
    ) -> crate::Result<crate::uncertainty::ProjectedInverse> {
        let mut held: Vec<bool> = self
            .joint_bounds
            .iter()
            .zip(&self.theta)
            .map(|(bound, &value)| {
                bound.is_some_and(|bound| value <= bound.lower || value >= bound.upper)
            })
            .collect();
        for capture in &self.captures {
            if capture.pin.is_some() {
                for slot in capture.slots {
                    held[slot] = true;
                }
            }
        }
        linear.model.uncertainty_inverse(&held)
    }

    pub(super) fn response_covariances(
        &self,
        linear: &ComponentLinearization,
        inverse: &crate::uncertainty::ProjectedInverse,
    ) -> crate::Result<Vec<(usize, looklab_model::file::ResponseCovarianceEstimate)>> {
        use looklab_model::file::{
            MissingResponseCovariance, ResponseCovarianceAbsence, ResponseCovarianceEstimate,
        };
        if self
            .realizations
            .iter()
            .all(|block| block.response.is_empty())
        {
            return Ok(Vec::new());
        }
        let n = self.dim;
        let images: Vec<_> = self
            .realizations
            .iter()
            .flat_map(|block| &block.problem.images)
            .collect();
        let mut scores = vec![vec![0.0; n]; images.len()];
        let mut active = vec![false; images.len()];
        self.definition
            .visit_native(
                &self.theta,
                &self.sigma,
                0..self.samples(),
                false,
                &mut |mapped, _, row| {
                    active[row.cluster] |= row.sample_weight > 0.0;
                    for &(column, _, term, _) in mapped {
                        scores[row.cluster][column as usize] += row.weight * term;
                    }
                    Some(())
                },
            )
            .ok_or(crate::FitError::UncertaintySolve)?;
        let scores =
            crate::uncertainty::clustered_scores(
                images.into_iter().zip(scores).zip(active).filter_map(
                    |((image, score), active)| active.then_some((image.capture_key, score)),
                ),
            );
        let (factor, band_factor) = crate::uncertainty::response_cluster_factors(
            scores.len(),
            self.options.fit.sandwich_correction,
        );
        let mut output = Vec::new();
        let mut applied = vec![0.0; n];
        for block in &self.realizations {
            let r = block.response.len();
            if r == 0 {
                continue;
            }
            let ids = &block.problem.parameter_ids;
            let mut covariance = vec![0.0; r * r];
            let mut band_matrix = None;
            let mut missing = Vec::new();
            let local_clusters = crate::uncertainty::clustered_scores(
                block
                    .problem
                    .images
                    .iter()
                    .filter(|image| image.has_likelihood_mass())
                    .map(|image| (image.capture_key, Vec::new())),
            )
            .len();
            if local_clusters < 2 {
                missing.extend(
                    ids.iter()
                        .cloned()
                        .map(|parameter| MissingResponseCovariance {
                            parameter,
                            reason: ResponseCovarianceAbsence::InsufficientClusters,
                        }),
                );
            } else {
                let columns: Vec<Vec<f64>> = block
                    .response
                    .iter()
                    .zip(&block.response_beta)
                    .zip(ids)
                    .map(|((&slot, &beta), id)| {
                        let entries = core::iter::once((slot, [1.0, 0.0, 0.0]))
                            .chain(beta.map(|beta| (beta, [-1.0, 0.0, 0.0])));
                        if inverse.masked(entries)[0] {
                            missing.push(MissingResponseCovariance {
                                parameter: id.clone(),
                                reason: ResponseCovarianceAbsence::FactorizationFailed,
                            });
                        }
                        (0..n)
                            .map(|i| {
                                inverse[i * n + slot]
                                    - beta.map_or(0.0, |beta| inverse[i * n + beta])
                            })
                            .collect()
                    })
                    .collect();
                let mut projected = vec![0.0; r];
                for score in &scores {
                    for (value, column) in projected.iter_mut().zip(&columns) {
                        *value = crate::solve::dot(score, column);
                    }
                    for i in 0..r {
                        for j in 0..=i {
                            covariance[i * r + j] += factor * projected[i] * projected[j];
                        }
                    }
                }
                let band_extra = band_factor.get() * band_factor.get() - 1.0;
                let mut band: Vec<_> = covariance.iter().map(|value| value * band_extra).collect();
                for (i, column) in columns.iter().enumerate() {
                    linear.model.uncertainty_prior_action(column, &mut applied);
                    for (j, other) in columns[..=i].iter().enumerate() {
                        covariance[i * r + j] += crate::solve::dot(other, &applied);
                        covariance[j * r + i] = covariance[i * r + j];
                        band[i * r + j] += covariance[i * r + j];
                        band[j * r + i] = band[i * r + j];
                    }
                }
                band_matrix = Some(band);
            }
            output.push((
                block.state_index,
                ResponseCovarianceEstimate {
                    matrix: covariance,
                    missing,
                    band_factor: if local_clusters < 2 {
                        Default::default()
                    } else {
                        band_factor
                    },
                    band_matrix,
                },
            ));
        }
        Ok(output)
    }

    pub(super) fn probe_moments(
        &self,
        linear: &ComponentLinearization,
        inverse: &crate::uncertainty::ProjectedInverse,
        designated: &[bool],
        historical: bool,
    ) -> crate::Result<std::collections::BTreeMap<LookId, Vec<crate::uncertainty::JointProbeMoment>>>
    {
        use crate::uncertainty::JointProbeMoment;
        let n = self.dim;
        let cluster_count = self
            .realizations
            .iter()
            .map(|block| block.problem.images.len())
            .sum();
        let mut scores = vec![vec![0.0; n]; cluster_count];
        let mut active = vec![false; cluster_count];
        let sample_count = self
            .realizations
            .iter()
            .map(|block| block.problem.samples.len())
            .sum();
        self.definition
            .visit_native(
                &self.theta,
                &self.sigma,
                0..sample_count,
                false,
                &mut |mapped, _, row| {
                    active[row.cluster] |= row.sample_weight > 0.0;
                    for &(column, _, term, _) in mapped {
                        scores[row.cluster][column as usize] += row.weight * term;
                    }
                    Some(())
                },
            )
            .ok_or(crate::FitError::UncertaintySolve)?;
        let clusters = active.into_iter().filter(|&active| active).count();
        let fit_covariance = crate::uncertainty::fit_covariance_state(clusters);
        let factor = if self.options.fit.sandwich_correction || !fit_covariance.is_complete() {
            crate::uncertainty::small_cluster_factor(clusters)
        } else {
            1.0
        };
        let band_factor = if self.options.fit.sandwich_correction {
            crate::uncertainty::small_cluster_band_factor(clusters)
        } else {
            Default::default()
        };
        let mut prior_gradient: Vec<_> = linear.model.rhs.iter().map(|&value| -value).collect();
        for score in &scores {
            for (value, term) in prior_gradient.iter_mut().zip(score) {
                *value -= term;
            }
        }
        let mut z: [Vec<f64>; 4] = core::array::from_fn(|_| vec![0.0; n]);
        let mut applied = vec![0.0; n];
        let mut jac = Jac::default();
        let mut entries = Vec::new();
        let mut moments = std::collections::BTreeMap::new();
        for (family_index, family) in self.families.iter().enumerate() {
            let mut local = vec![0.0; family.layout.total];
            for (position, &coordinate) in family.look_coords.iter().enumerate() {
                local[coordinate] = self.theta[family.start + position];
            }
            let look = family.layout.look(&local);
            let clip = historical.then(|| self.nominal_realization(family_index, designated).clip);
            for i in 0..n {
                z[3][i] = clip.map_or(0.0, |column| inverse[i * n + column]);
            }
            let mut family_moments = Vec::new();
            for probe in &looklab_model::probes::v1().probes {
                let _ = crate::predict::evaluate_probe(&look, &family.layout, probe.xyz, &mut jac);
                let mut masked = [false; 3];
                entries.clear();
                for (&column, derivative) in jac.cols.iter().zip(&jac.derivs) {
                    let slot = family.look_joint[column as usize];
                    let derivative = core::array::from_fn(|a| {
                        if derivative[a].is_finite() {
                            derivative[a]
                        } else {
                            masked[a] = true;
                            0.0
                        }
                    });
                    if slot != u32::MAX {
                        entries.push((slot as usize, derivative));
                    }
                }
                let unknown = inverse.masked(entries.iter().copied());
                for a in 0..3 {
                    masked[a] |= unknown[a];
                }
                for i in 0..n {
                    let mut sums = [0.0; 3];
                    for &(column, derivative) in &entries {
                        let value = inverse[i * n + column];
                        for a in 0..3 {
                            sums[a] += value * derivative[a];
                        }
                    }
                    for a in 0..3 {
                        z[a][i] = sums[a];
                    }
                }
                let mut covariance = [[0.0; 4]; 4];
                for score in &scores {
                    let values: [f64; 4] =
                        core::array::from_fn(|a| crate::solve::dot(score, &z[a]));
                    for a in 0..4 {
                        for b in 0..4 {
                            covariance[a][b] += factor * values[a] * values[b];
                        }
                    }
                }
                let sampling = covariance;
                if self.options.fit.prior_floor {
                    for b in 0..4 {
                        linear.model.uncertainty_prior_action(&z[b], &mut applied);
                        for a in 0..4 {
                            covariance[a][b] += crate::solve::dot(&z[a], &applied);
                        }
                    }
                }
                let bias: [f64; 4] =
                    core::array::from_fn(|a| crate::solve::dot(&z[a], &prior_gradient));
                family_moments.push(JointProbeMoment {
                    fit_covariance,
                    band_factor,
                    sampling,
                    covariance: core::array::from_fn(|a| {
                        core::array::from_fn(|b| covariance[a][b])
                    }),
                    clip_cross: core::array::from_fn(|a| {
                        0.5 * (covariance[a][3] + covariance[3][a])
                    }),
                    clip_variance: covariance[3][3],
                    bias: [bias[0], bias[1], bias[2]],
                    clip_bias: bias[3],
                    masked,
                    clip_unknown: clip.is_some_and(|slot| inverse.unknown_coordinate(slot)),
                });
            }
            moments.insert(family.id.clone(), family_moments);
        }
        Ok(moments)
    }

    pub(super) fn sigma_log(&self) -> &[f64] {
        &self.sigma
    }

    pub(super) fn contributors(&self) -> &[super::ContributorId] {
        &self.definition.contributors
    }

    pub(super) fn dimension(&self) -> usize {
        self.definition.dim
    }

    pub(super) fn outer_count(&self) -> usize {
        self.definition.outer_count
    }

    pub(super) fn image_start(&self) -> usize {
        self.definition.image_start
    }

    pub(super) fn family_endpoint_states(&self) -> Vec<FamilyEndpointState<'_>> {
        self.definition
            .families
            .iter()
            .map(|family| FamilyEndpointState {
                id: &family.id,
                lambdas: family.lambdas,
                residual_free: &family.residual_free,
                layout: crate::fit::endpoint::LayoutIdentity::of(&family.layout),
            })
            .collect()
    }

    fn nominal_realization(&self, family: usize, designated: &[bool]) -> &RealizationBlock {
        let mut blocks = self
            .realizations
            .iter()
            .filter(|block| block.family == family);
        blocks
            .clone()
            .rfind(|block| designated[self.body_index[block.body]])
            .or_else(|| blocks.next())
            .expect("component family has native realizations")
    }

    pub(super) fn nominal_clip(&self, family: &LookId, designated: &[bool]) -> Option<f64> {
        let family = self.families.iter().position(|block| &block.id == family)?;
        Some(self.theta[self.nominal_realization(family, designated).clip])
    }

    pub(super) fn calibration_probe_covariance(
        &self,
        inverse: &[f64],
        input: &HierInput,
        calibration: Option<&CalibrationJointCovariance>,
    ) -> crate::Result<Vec<ProbeCalibrationCovariance>> {
        let complete = calibration.is_some();
        let legacy;
        let calibration = if let Some(calibration) = calibration {
            calibration
        } else {
            let mut coordinates = Vec::new();
            let mut lower = Vec::new();
            for &index in &self.body_index {
                let body = &input.bodies[index];
                let delta = body.transform.covariance();
                for (row, axis) in DeltaAxis::ALL.into_iter().enumerate() {
                    lower.resize(lower.len() + coordinates.len() - row, 0.0);
                    lower.extend_from_slice(&delta.as_array()[row][..=row]);
                    coordinates.push(CalibrationCoordinate::Delta(body.id.clone(), axis));
                }
            }
            if lower.iter().all(|&entry| entry == 0.0) {
                return Ok(Vec::new());
            }
            legacy = CalibrationJointCovariance::new(coordinates, lower)?;
            &legacy
        };
        let index = calibration.index();
        let missing = || crate::FitError::Hierarchy("missing pinned calibration coordinate".into());
        let mut bodies = Vec::with_capacity(self.bodies.len());
        for &input_index in &self.body_index {
            let id = &input.bodies[input_index].id;
            let mut delta = [0; 6];
            for (slot, axis) in delta.iter_mut().zip(DeltaAxis::ALL) {
                *slot = self.dim
                    + index
                        .get(&CalibrationCoordinate::Delta(id.clone(), axis))
                        .ok_or_else(missing)?;
            }
            let mut xi = Vec::new();
            let mut omega = Vec::new();
            for (coordinate, &slot) in &index {
                match coordinate {
                    CalibrationCoordinate::ModeExposure(body, mode) if body == id => {
                        xi.push((*mode, self.dim + slot));
                    }
                    CalibrationCoordinate::ModeWhiteBalance(body, class, axis) if body == id => {
                        omega.push((*class, *axis, self.dim + slot));
                    }
                    _ => {}
                }
            }
            bodies.push(CalibrationBodyColumns { delta, xi, omega });
        }
        let mut captures = Vec::with_capacity(self.captures.len());
        for capture in &self.captures {
            let slots = if let Some(pin) = capture.pin.filter(|_| complete) {
                let mut slots = [0; 3];
                for (slot, axis) in slots.iter_mut().zip(CaptureAxis::ALL) {
                    *slot = self.dim
                        + index
                            .get(&CalibrationCoordinate::Capture(pin.id, axis))
                            .ok_or_else(missing)?;
                }
                Some(slots)
            } else {
                None
            };
            captures.push(slots);
        }
        let columns = CalibrationDerivativeColumns { bodies, captures };
        let n = calibration.coordinates().len();
        let mut rhs = vec![vec![0.0; self.dim]; n];
        // H_ff dθ_f / dθ_p = −H_fp at the native endpoint.
        self.definition
            .visit_native_with_calibration(
                &self.theta,
                &self.sigma,
                0..self
                    .realizations
                    .iter()
                    .map(|block| block.problem.samples.len())
                    .sum(),
                false,
                Some(&columns),
                &mut |mapped, penalty, row| {
                    for (column, pin_jac, _, pin_axes) in
                        mapped.iter().filter(|entry| entry.0 as usize >= self.dim)
                    {
                        let rhs = &mut rhs[*column as usize - self.dim];
                        let observed_pin = row.observed.action(*pin_jac);
                        let projected: [f64; DOMAIN_AXES] = core::array::from_fn(|axis| {
                            crate::solve::dot(&penalty[axis], pin_axes)
                        });
                        for &(column, fit_jac, _, fit_axes) in
                            mapped.iter().filter(|entry| (entry.0 as usize) < self.dim)
                        {
                            rhs[column as usize] -= row.weight * dot3(fit_jac, observed_pin)
                                + crate::solve::dot(&fit_axes, &projected);
                        }
                    }
                    Some(())
                },
            )
            .ok_or_else(|| {
                crate::FitError::Hierarchy("calibration probe derivatives unavailable".into())
            })?;
        let family = &self.families[0];
        let mut local = vec![0.0; family.layout.total];
        for (position, &coordinate) in family.look_coords.iter().enumerate() {
            local[coordinate] = self.theta[family.start + position];
        }
        let look = family.layout.look(&local);
        let clip = looklab_model::output::REFERENCE_CLIP_K;
        let space = looklab_model::output::REFERENCE_OUTPUT_PIN.space();
        let mut solutions = vec![vec![0.0; family.look_coords.len()]; n];
        for (rhs, solution) in rhs.iter().zip(&mut solutions) {
            if rhs.iter().all(|&value| value == 0.0) {
                continue;
            }
            for (position, value) in solution.iter_mut().enumerate() {
                let row = family.start + position;
                *value = crate::solve::dot(&inverse[row * self.dim..(row + 1) * self.dim], rhs);
            }
        }
        let mut jac = Jac::default();
        let mut pre_jac = vec![[0.0; 3]; n];
        let mut post_jac = vec![[0.0; 3]; n];
        let probes = looklab_model::probes::v1();
        let mut covariance = Vec::with_capacity(probes.probes.len());
        for probe in &probes.probes {
            let mut moment = ProbeCalibrationCovariance::default();
            let pre = crate::predict::evaluate_probe(&look, &family.layout, probe.xyz, &mut jac);
            let chain = crate::predict::clip_jacobian(pre, space, clip);
            pre_jac.fill([0.0; 3]);
            for (&column, gradient) in jac.cols.iter().zip(&jac.derivs) {
                let Some(slot) = family
                    .look_joint
                    .get(column as usize)
                    .copied()
                    .filter(|slot| *slot != u32::MAX)
                else {
                    continue;
                };
                for (derivative, solution) in pre_jac.iter_mut().zip(&solutions) {
                    for (value, gradient) in derivative.iter_mut().zip(gradient) {
                        *value += gradient * solution[slot as usize - family.start];
                    }
                }
            }
            for (post, &pre) in post_jac.iter_mut().zip(&pre_jac) {
                *post = chain.mul_vec(pre);
            }
            if pre_jac
                .iter()
                .chain(&post_jac)
                .flatten()
                .any(|value| !value.is_finite())
            {
                moment.unavailable = true;
            } else {
                for (output, jac) in [(&mut moment.pre, &pre_jac), (&mut moment.post, &post_jac)] {
                    for (i, left) in jac.iter().enumerate() {
                        for (j, right) in jac.iter().enumerate() {
                            let entry = calibration.at(i, j);
                            for (row, entries) in output.iter_mut().enumerate() {
                                for (column, value) in entries.iter_mut().enumerate() {
                                    *value += left[row] * entry * right[column];
                                }
                            }
                        }
                    }
                }
            }
            covariance.push(moment);
        }
        Ok(covariance)
    }

    pub(super) fn capture_covariance(
        &self,
        model: &JointModel<'_>,
        solve: &fit::JointSolve,
        calibration: Option<&CalibrationJointCovariance>,
    ) -> crate::Result<Vec<crate::CaptureNuisance>> {
        let mut workspace = None;
        let calibration_index = calibration.map(CalibrationJointCovariance::index);
        let mut records = Vec::new();
        for capture in &self.captures {
            let Some(id) = capture.id else { continue };
            if let Some(pin) = capture.pin {
                records.push(pin);
                continue;
            }
            let mut block = [[0.0; 3]; 3];
            if let Some((calibration, index)) = calibration.zip(calibration_index.as_ref()) {
                let slots =
                    CaptureAxis::ALL.map(|axis| index[&CalibrationCoordinate::Capture(id, axis)]);
                block = slots.map(|i| slots.map(|j| calibration.at(i, j)));
            } else {
                let (rhs, solution, scratch, product) = workspace.get_or_insert_with(|| {
                    (
                        vec![0.0; model.dim],
                        vec![0.0; model.dim],
                        fit::CoupledScratch::new(model),
                        vec![0.0; model.dim],
                    )
                });
                for (axis, &column) in capture.slots.iter().enumerate() {
                    rhs.fill(0.0);
                    rhs[column] = 1.0;
                    self.inverse_action(model, solve, rhs, solution, scratch, product)?;
                    for (row, &slot) in capture.slots.iter().enumerate() {
                        block[row][axis] = solution[slot];
                    }
                }
            }
            records.push(crate::CaptureNuisance {
                id,
                exposure: self.theta[capture.slots[0]],
                wb_log_r: self.theta[capture.slots[1]],
                wb_log_b: self.theta[capture.slots[2]],
                covariance: core::array::from_fn(|i| {
                    core::array::from_fn(|j| 0.5 * (block[i][j] + block[j][i]))
                }),
            });
        }
        Ok(records)
    }

    pub(super) fn calibration_joint_covariance(
        &self,
        model: &JointModel<'_>,
        solve: &fit::JointSolve,
        input: &HierInput,
    ) -> crate::Result<CalibrationJointCovariance> {
        let mut coordinates = Vec::new();
        let mut slots = Vec::new();
        for (body_index, (body, &index)) in self.bodies.iter().zip(&self.body_index).enumerate() {
            let BodyBlock::Free(body) = body else {
                continue;
            };
            let id = &input.bodies[index].id;
            for (slot, axis) in body.delta.into_iter().zip(DeltaAxis::ALL) {
                coordinates.push(CalibrationCoordinate::Delta(id.clone(), axis));
                slots.push(Some(slot));
            }
            for mode in unique_modes(&self.realizations, body_index) {
                coordinates.push(CalibrationCoordinate::ModeExposure(id.clone(), mode));
                slots.push(
                    body.xi
                        .iter()
                        .find(|(candidate, _)| *candidate == mode)
                        .map(|(_, slot)| *slot),
                );
            }
            for class in unique_wb_modes(&self.realizations, body_index) {
                let wb = body
                    .omega
                    .iter()
                    .find(|(candidate, _)| *candidate == class)
                    .map(|(_, slots)| *slots);
                for (channel, axis) in WbAxis::ALL.into_iter().enumerate() {
                    coordinates.push(CalibrationCoordinate::ModeWhiteBalance(
                        id.clone(),
                        class,
                        axis,
                    ));
                    slots.push(wb.map(|slots| slots[channel]));
                }
            }
        }
        for capture in &self.captures {
            let Some(id) = capture.id else { continue };
            for (slot, axis) in capture.slots.into_iter().zip(CaptureAxis::ALL) {
                coordinates.push(CalibrationCoordinate::Capture(id, axis));
                slots.push(Some(slot));
            }
        }
        let mut lower = vec![0.0; slots.len() * (slots.len() + 1) / 2];
        let mut rhs = vec![0.0; model.dim];
        let mut solution = vec![0.0; model.dim];
        let mut scratch = fit::CoupledScratch::new(model);
        let mut product = vec![0.0; model.dim];
        for (column, &slot) in slots.iter().enumerate() {
            let Some(slot) = slot else { continue };
            rhs.fill(0.0);
            rhs[slot] = 1.0;
            // The capture exposure reference is among the model's projected constraints.
            self.inverse_action(
                model,
                solve,
                &mut rhs,
                &mut solution,
                &mut scratch,
                &mut product,
            )?;
            for (row, &slot) in slots.iter().enumerate() {
                let Some(slot) = slot else { continue };
                let (i, j) = (row.max(column), row.min(column));
                lower[i * (i + 1) / 2 + j] += if row == column {
                    solution[slot].max(0.0)
                } else {
                    0.5 * solution[slot]
                };
            }
        }
        CalibrationJointCovariance::new(coordinates, lower)
    }

    pub(super) fn preserves_family_coordinates(
        &self,
        saved: &std::collections::BTreeMap<LookId, Vec<f64>>,
    ) -> bool {
        self.families.iter().all(|family| {
            let Some(saved) = saved.get(&family.id) else {
                return false;
            };
            if saved.len() < family.layout.residual.end {
                return false;
            }
            let mut active = family.look_coords.iter().enumerate().peekable();
            saved[..family.layout.residual.end]
                .iter()
                .enumerate()
                .all(|(coordinate, saved)| {
                    let actual = match active.peek() {
                        Some((position, local)) if **local == coordinate => {
                            let value = self.theta[family.start + *position];
                            active.next();
                            value
                        }
                        _ => 0.0,
                    };
                    actual.to_bits() == saved.to_bits()
                })
        })
    }

    fn exposure_rows(&self) -> Vec<Vec<(usize, f64)>> {
        self.exposure_constraints
            .iter()
            .map(|constraint| constraint.row.clone())
            .collect()
    }

    fn exposure_feasible(&self, theta: &[f64]) -> bool {
        self.exposure_constraints.iter().all(|constraint| {
            let sum: f64 = constraint
                .row
                .iter()
                .map(|&(slot, weight)| weight * theta[slot])
                .sum();
            (sum - constraint.target).abs() <= 1e-10 * constraint.total_weight
        })
    }

    pub(super) fn objective(&self, theta: &[f64]) -> Option<f64> {
        if !self.exposure_feasible(theta) {
            return None;
        }
        self.sweep_inner(theta, false, None, &mut |_, _, _| {})
            .map(|sweep| sweep.cost)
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
        if !self.exposure_feasible(theta) {
            return Err(SolveFailure::Nonfinite);
        }
        let frozen = self.freeze_rows(theta);
        let raw_len = frozen.raw_len();
        let mut cache = RowCache::with_budget(budget, frozen.sample_count());
        let images: Vec<Vec<usize>> = self
            .captures
            .iter()
            .map(|capture| capture.slots.to_vec())
            .collect();
        let mut accumulator = JointRowAccumulator::new(
            &images,
            self.dim,
            self.outer_count,
            self.image_start - self.outer_count,
        )?;
        let layout = row_groups::GroupLayout::new(&self.families, self.dim);
        let mut groups = row_groups::GroupAccumulator::new(&layout);
        let mut assembly_curvature_rows = 0;
        let mut sweep = self
            .sweep_with_rows(
                theta,
                Some(&layout),
                &mut |row, curvature, contributions| {
                    match contributions {
                        Some(contributions) => groups.apply(&contributions),
                        None => groups.push(&layout, &row),
                    }
                    accumulator.push(&row, false);
                    assembly_curvature_rows += usize::from(curvature.is_some());
                    cache.push(cached_row::CachedRow { row, curvature });
                },
            )
            .ok_or(SolveFailure::Nonfinite)?;
        self.hold_active_bounds(theta, &mut sweep);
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
            groups: groups.finish(&layout, &self.families),
            outer_count: self.outer_count,
            border_count: self.image_start - self.outer_count,
            image_width: 3,
            robust: false,
            second: false,
        }
        .into_model_with_accumulator(accumulator)?;
        model.set_exposure_constraints(self.exposure_rows())?;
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
        if !self.exposure_feasible(theta) {
            return Err(SolveFailure::Nonfinite);
        }
        self.sweep(theta, true)
            .map(|mut sweep| {
                self.hold_active_bounds(theta, &mut sweep);
                sweep
            })
            .and_then(|sweep| self.assemble(sweep))
            .ok_or(SolveFailure::Nonfinite)
    }

    /// Objective value, gradient and curvature pieces at `theta`. `rows_wanted`
    /// also retains the joint rows and per-sample curvature used by the linear
    /// model; the trial path only needs the cost and the feasibility verdict.
    #[cfg(all(test, feature = "synth"))]
    fn sweep(&self, theta: &[f64], rows_wanted: bool) -> Option<Sweep> {
        if !rows_wanted {
            return self.sweep_inner(theta, false, None, &mut |_, _, _| {});
        }
        let mut rows: Vec<JointRow> = Vec::new();
        let mut row_curvatures: Vec<RowCurvature> = Vec::new();
        let mut sweep = self.sweep_with_rows(theta, None, &mut |row, curvature, _| {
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
    /// With `groups`, concurrent evaluation hands `visitor` each row's contributions to them;
    /// otherwise the contributions are `None`.
    fn sweep_with_rows(
        &self,
        theta: &[f64],
        groups: Option<&row_groups::GroupLayout>,
        visitor: &mut RowVisitor<'_>,
    ) -> Option<Sweep> {
        self.sweep_inner(theta, true, groups, visitor)
    }

    fn sweep_inner(
        &self,
        theta: &[f64],
        rows_wanted: bool,
        groups: Option<&row_groups::GroupLayout>,
        visitor: &mut RowVisitor<'_>,
    ) -> Option<Sweep> {
        let mut rhs = vec![0.0_f64; self.dim];
        let mut fixed = vec![0.0_f64; self.dim];
        let mut floor = vec![0.0_f64; self.dim];
        let mut data_diagonal = vec![0.0_f64; self.dim];
        let mut penalty_diagonal = vec![0.0_f64; self.dim];
        let mut penalty: Vec<(u32, u32, f64)> = Vec::new();
        let mut cost = 0.0;
        let mut pairs: Vec<Vec<SigmaSample>> = vec![Vec::new(); self.contributors.len()];
        let mut gradient = vec![0.0_f64; self.dim];

        for family in &self.families {
            let (identity, smoothness) = look_prior(family);
            for (position, _) in family.look_coords.iter().enumerate() {
                let joint = family.start + position;
                let (weight, mean) = identity[position];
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
            let BodyBlock::Free(body) = body else {
                continue;
            };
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
            for (mode, slot) in &body.xi {
                let value = theta[*slot] - body_data.nominal_mode_offsets[mode].ev();
                fixed[*slot] += mode_precision;
                floor[*slot] += mode_precision;
                gradient[*slot] += mode_precision * value;
                cost += 0.5 * mode_precision * value * value;
            }
            let wb_precision =
                1.0 / (self.options.fit.body_wb_prior_sd.0 * self.options.fit.body_wb_prior_sd.0);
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

        let nu = self.options.fit.nu;
        let mut accumulate = |mapped: &[Mapped], penalty_gn: &PenaltyGn, row: &NativeRow| {
            let weight = row.sample_weight;
            let squared = row.squared;
            let variance = row.variance;
            match row.slab {
                Some((value, sigma)) => {
                    cost += weight * (value + row.penalty_value);
                    if rows_wanted
                        && weight > 0.0
                        && (!self.options.body_pin.fixed()
                            || !self
                                .options
                                .pinned_sigma
                                .contains_key(&self.contributors[row.contributor]))
                    {
                        pairs[row.contributor].push(SigmaSample::Slab(sigma));
                    }
                }
                None => {
                    cost += weight
                        * (0.5 * (nu + 3.0) * libm::log1p(squared / (nu * variance))
                            + 1.5 * libm::log(variance)
                            + row.penalty_value);
                    if rows_wanted
                        && weight > 0.0
                        && (!self.options.body_pin.fixed()
                            || !self
                                .options
                                .pinned_sigma
                                .contains_key(&self.contributors[row.contributor]))
                    {
                        pairs[row.contributor].push(SigmaSample::Point { weight, squared });
                    }
                }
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
        };
        let rows = 0..self.definition.sample_count();
        if super::concurrency::concurrent_rows(self.options.threads, rows.len()) {
            let definition = &*self.definition;
            let sigma = &self.sigma;
            let produce = |range: core::ops::Range<usize>| {
                let mut evaluated = Vec::with_capacity(range.len());
                let complete = definition
                    .visit_native(
                        theta,
                        sigma,
                        range,
                        rows_wanted,
                        &mut |mapped, penalty_gn, mut row| {
                            let retained = rows_wanted.then(|| {
                                let joint_row = retained_row(
                                    mapped,
                                    row.image,
                                    row.weight,
                                    row.robust,
                                    row.observed,
                                    penalty_gn,
                                );
                                let contributions =
                                    groups.map(|layout| layout.contributions(&joint_row));
                                (joint_row, row.curvature.take(), contributions)
                            });
                            evaluated.push((mapped.to_vec(), *penalty_gn, row, retained));
                            Some(())
                        },
                    )
                    .is_some();
                (evaluated, complete)
            };
            super::concurrency::ordered_chunks(
                self.options.threads,
                rows,
                &produce,
                &mut |(evaluated, complete)| {
                    for (mapped, penalty_gn, row, retained) in evaluated {
                        accumulate(&mapped, &penalty_gn, &row);
                        if let Some((joint_row, row_curvature, contributions)) = retained {
                            visitor(joint_row, row_curvature, contributions);
                        }
                    }
                    complete.then_some(())
                },
            )?;
        } else {
            self.definition.visit_native(
                theta,
                &self.sigma,
                rows,
                rows_wanted,
                &mut |mapped, penalty_gn, row| {
                    accumulate(mapped, penalty_gn, &row);
                    if rows_wanted {
                        let (joint_row, row_curvature) = row.into_row(mapped, penalty_gn);
                        visitor(joint_row, row_curvature, None);
                    }
                    Some(())
                },
            )?;
        }

        // The D prior on `D = s − β_k` is rank one in `(s, β_k)`, so its diagonal floor is
        // zero there. Half of `β_k`'s floor is split evenly over its `n` increments: with
        // `q = floor_β / 2n`, `[[P, −P], [−P, P + q]] ⪰ diag(Pq/(P + q), 0)`.
        let mut shared: Vec<(usize, usize)> = Vec::new();
        for beta in self
            .realizations
            .iter()
            .flat_map(|block| block.response_beta.iter())
            .flatten()
        {
            match shared.iter_mut().find(|(joint, _)| joint == beta) {
                Some(entry) => entry.1 += 1,
                None => shared.push((*beta, 1)),
            }
        }
        let shares: Vec<(usize, f64)> = shared
            .iter()
            .map(|(joint, count)| (*joint, floor[*joint] / (2.0 * *count as f64)))
            .collect();
        for (joint, _) in &shared {
            floor[*joint] *= 0.5;
        }
        for block in &self.realizations {
            let response_precision = super::RESPONSE_PRIOR_PRECISION;
            let coefficients = response_coefficients(block, theta);
            let (clip_mean, clip_sd) = self.options.fit.clip_prior;
            let precision = 1.0 / (clip_sd * clip_sd);
            let value = theta[block.clip] - clip_mean;
            gradient[block.clip] += precision * value;
            fixed[block.clip] += precision;
            floor[block.clip] += precision;
            cost += 0.5 * precision * value * value;
            for ((slot, beta), value) in block
                .response
                .iter()
                .zip(&block.response_beta)
                .zip(&coefficients)
            {
                gradient[*slot] += response_precision * value;
                fixed[*slot] += response_precision;
                cost += 0.5 * response_precision * value * value;
                match beta {
                    None => floor[*slot] += response_precision,
                    Some(beta) => {
                        gradient[*beta] -= response_precision * value;
                        fixed[*beta] += response_precision;
                        penalty.push((*slot as u32, *beta as u32, -response_precision));
                        penalty.push((*beta as u32, *slot as u32, -response_precision));
                        let share = shares
                            .iter()
                            .find(|(joint, _)| joint == beta)
                            .map_or(0.0, |(_, share)| *share);
                        floor[*slot] += response_precision * share / (response_precision + share);
                    }
                }
            }
            for &(row, column, value) in &block.response_penalty {
                let rows = [
                    (block.response[row], 1.0),
                    (block.response_beta[row].unwrap_or(usize::MAX), -1.0),
                ];
                let columns = [
                    (block.response[column], 1.0),
                    (block.response_beta[column].unwrap_or(usize::MAX), -1.0),
                ];
                cost += 0.5 * value * coefficients[row] * coefficients[column];
                for (row_joint, row_sign) in rows {
                    if row_joint == usize::MAX {
                        continue;
                    }
                    gradient[row_joint] += row_sign * value * coefficients[column];
                    for (column_joint, column_sign) in columns {
                        if column_joint == usize::MAX {
                            continue;
                        }
                        let entry = row_sign * column_sign * value;
                        penalty.push((row_joint as u32, column_joint as u32, entry));
                        if row_joint == column_joint {
                            penalty_diagonal[row_joint] += entry;
                        }
                    }
                }
            }
        }
        let exposure_precision =
            1.0 / (self.options.fit.exposure_prior_sd * self.options.fit.exposure_prior_sd);
        let wb_precision =
            1.0 / (self.options.fit.capture_wb_prior_sd.0 * self.options.fit.capture_wb_prior_sd.0);
        for capture in &self.captures {
            for (channel, slot) in capture.slots.into_iter().enumerate() {
                let (center, precision) = if let Some(pin) = capture.pin {
                    ([pin.exposure, pin.wb_log_r, pin.wb_log_b][channel], 1.0)
                } else if channel == 0 {
                    (capture.hint, exposure_precision)
                } else {
                    (0.0, wb_precision)
                };
                let value = theta[slot] - center;
                gradient[slot] += precision * value;
                fixed[slot] += precision;
                floor[slot] += precision;
                cost += 0.5 * precision * value * value;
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
        let mut model = JointModelParts {
            images: self
                .captures
                .iter()
                .map(|capture| capture.slots.to_vec())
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
        model.set_exposure_constraints(self.exposure_rows()).ok()?;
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
            look_map.insert(family.id.clone(), family.layout.look(&local));
            // This layout belongs to one realization; retain the pooled-family tail.
            family_theta
                .entry(family.id.clone())
                .and_modify(|theta| {
                    theta[..family.layout.residual.end]
                        .copy_from_slice(&local[..family.layout.residual.end]);
                })
                .or_insert(local);
            for (firmware_id, range) in &family.firmware {
                firmware.insert(
                    firmware_id.clone(),
                    [self.theta[range[0]], self.theta[range[1]]],
                );
            }
        }
        for (local_body, block) in self.bodies.iter().enumerate() {
            let BodyBlock::Free(block) = block else {
                continue;
            };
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
            state.coefficients = response_coefficients(block, &self.theta);
            if let Some(template) = &block.template {
                let mut params = crate::layout::Params::initial(
                    block.problem.layout.clone(),
                    block.problem.contributors.len(),
                );
                for (index, value) in state.coefficients.iter().enumerate() {
                    params.theta[block.problem.layout.response.start + index] = *value;
                }
                state.response = Some(
                    crate::fit::build_control_response(
                        template.clone(),
                        &block.problem,
                        &params,
                        block.problem.parameter_ids.clone(),
                        None,
                    )
                    .model,
                );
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

    fn inverse_action(
        &self,
        model: &JointModel<'_>,
        solve: &fit::JointSolve,
        rhs: &mut [f64],
        solution: &mut [f64],
        scratch: &mut fit::CoupledScratch,
        product: &mut [f64],
    ) -> crate::Result<()> {
        let project = |direction: &mut [f64]| {
            model.project_exposure(direction);
            for (slot, bound) in self.joint_bounds.iter().enumerate() {
                if bound.is_some_and(|bound| {
                    self.theta[slot] <= bound.lower || self.theta[slot] >= bound.upper
                }) {
                    direction[slot] = 0.0;
                }
            }
        };
        project(rhs);
        if rhs.iter().all(|&value| value == 0.0) {
            solution.fill(0.0);
            return Ok(());
        }
        let rhs_norm = crate::solve::dot(rhs, rhs);
        let report = crate::solve::conjugate_gradient_preconditioned(
            model.dim,
            |direction, out| {
                model.uncertainty_apply(direction, out);
                project(out);
            },
            |residual, out| {
                if solve
                    .precondition_coupled(model, residual, out, scratch)
                    .is_err()
                {
                    out.fill(f64::NAN);
                }
                project(out);
            },
            rhs,
            solution,
            4096,
            1e-7,
        );
        model.uncertainty_apply(solution, product);
        project(product);
        let error = product
            .iter()
            .zip(rhs.iter())
            .map(|(actual, expected)| (actual - expected) * (actual - expected))
            .sum::<f64>();
        if report.positive_curvature && error <= 1e-10 * rhs_norm {
            Ok(())
        } else {
            Err(crate::FitError::UncertaintySolve)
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

#[derive(Clone, Copy)]
pub(crate) struct CaptureObservation {
    pub(crate) capture: usize,
    pub(crate) family: usize,
    pub(crate) body: [Option<(usize, u32)>; 3],
}

fn exposure_constraints(
    blocks: &[RealizationBlock],
    bodies: &[BodyBlock],
    family_count: usize,
    captures: &[CaptureBlock],
) -> Vec<ExposureConstraint> {
    let observations: Vec<_> = blocks
        .iter()
        .flat_map(|block| {
            block
                .image_slot
                .iter()
                .zip(&block.tags)
                .map(move |(&capture, tag)| {
                    let body = match &bodies[block.body] {
                        BodyBlock::Fixed(_) => [None; 3],
                        BodyBlock::Free(_) => [
                            Some((block.body, tag.image.exposure_mode.0)),
                            Some((block.body, tag.wb_mode.0)),
                            Some((block.body, tag.wb_mode.0)),
                        ],
                    };
                    CaptureObservation {
                        capture,
                        family: block.family,
                        body,
                    }
                })
        })
        .collect();
    capture_constraints(&observations, family_count, captures, true)
}

pub(crate) fn capture_constraints(
    observations: &[CaptureObservation],
    family_count: usize,
    captures: &[CaptureBlock],
    free_origin: bool,
) -> Vec<ExposureConstraint> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut parents: Vec<usize> = (0..family_count).collect();
    fn root(parents: &[usize], mut node: usize) -> usize {
        while parents[node] != node {
            node = parents[node];
        }
        node
    }
    let mut owner = BTreeMap::new();
    for observation in observations {
        if let Some(other) = owner.insert(observation.capture, observation.family) {
            let a = root(&parents, other);
            let b = root(&parents, observation.family);
            parents[b] = a;
        }
    }
    let mut constraints = Vec::new();
    for channel in 0..3 {
        let mut sets = vec![BTreeSet::new(); family_count];
        let mut pinned = vec![false; family_count];
        let mut modes = BTreeMap::<(usize, u32), BTreeSet<usize>>::new();
        for observation in observations {
            let slot = observation.capture;
            let set = root(&parents, observation.family);
            if captures[slot].pin.is_some() {
                pinned[set] = true;
                continue;
            }
            sets[set].insert(slot);
            if let Some(mode) = observation.body[channel] {
                modes.entry(mode).or_default().insert(slot);
            }
        }
        let mut incidence = vec![0usize; captures.len()];
        for group in modes.values() {
            for &index in group {
                incidence[index] += 1;
            }
        }
        let mode_rows = modes.into_values().map(|group| {
            group
                .into_iter()
                .map(|i| (i, 1.0 / incidence[i] as f64))
                .collect::<Vec<_>>()
        });
        let origins = sets.into_iter().zip(pinned).filter_map(|(set, pinned)| {
            (free_origin && !pinned).then(|| set.into_iter().map(|i| (i, 1.0)).collect::<Vec<_>>())
        });
        let mut basis = Vec::<Vec<f64>>::new();
        for group in mode_rows.chain(origins) {
            if group.is_empty() {
                continue;
            }
            let mut direction = vec![0.0; captures.len()];
            for &(index, weight) in &group {
                direction[index] = weight;
            }
            let original_norm = libm::sqrt(crate::solve::dot(&direction, &direction));
            for _ in 0..2 {
                for row in &basis {
                    let along = crate::solve::dot(&direction, row);
                    for (value, coefficient) in direction.iter_mut().zip(row) {
                        *value -= along * coefficient;
                    }
                }
            }
            let norm = libm::sqrt(crate::solve::dot(&direction, &direction));
            if norm <= 1e-12 * original_norm {
                continue;
            }
            for value in &mut direction {
                *value /= norm;
            }
            basis.push(direction);
            let target = if channel == 0 {
                group
                    .iter()
                    .map(|&(i, weight)| weight * (captures[i].hint + captures[i].exposure_offset))
                    .sum()
            } else {
                0.0
            };
            let total_weight = group.iter().map(|&(_, weight)| weight).sum();
            constraints.push(ExposureConstraint {
                row: group
                    .into_iter()
                    .map(|(i, weight)| (captures[i].slots[channel], weight))
                    .collect(),
                target,
                total_weight,
            });
        }
        for capture in captures {
            if let Some(pin) = capture.pin {
                constraints.push(ExposureConstraint {
                    row: vec![(capture.slots[channel], 1.0)],
                    target: [
                        pin.exposure + capture.exposure_offset,
                        pin.wb_log_r,
                        pin.wb_log_b,
                    ][channel],
                    total_weight: 1.0,
                });
            }
            for alias in &capture.aliases {
                constraints.push(ExposureConstraint {
                    row: vec![(alias.slots[channel], 1.0), (capture.slots[channel], -1.0)],
                    target: if channel == 0 {
                        alias.exposure_offset - capture.exposure_offset
                    } else {
                        0.0
                    },
                    total_weight: 2.0,
                });
            }
        }
    }
    constraints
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

/// `D` of each response coordinate.
fn response_coefficients(block: &RealizationBlock, theta: &[f64]) -> Vec<f64> {
    block
        .response
        .iter()
        .zip(&block.response_beta)
        .map(|(slot, beta)| theta[*slot] - beta.map_or(0.0, |beta| theta[beta]))
        .collect()
}

struct ActiveLook {
    look: Look,
    tone_clamp: [ToneClamp; TONE_COEFS],
}

/// Per-realization preparation for evaluated Looks: the family base Look and the
/// firmware offsets are built once, and [`Self::build`] realizes one image at a time.
/// Callers keep only the template of the current image, so the workspace does not
/// scale with the number of images.
struct ActiveLookBuilder<'a> {
    problem: &'a Problem,
    firmware_keys: &'a [FamilyFirmwareId],
    coefficients: &'a [f64],
    base: Look,
    firmware: Vec<(FamilyFirmwareId, [f64; 2])>,
}

impl<'a> ActiveLookBuilder<'a> {
    fn new(
        family: &FamilyBlock,
        theta: &[f64],
        problem: &'a Problem,
        firmware_keys: &'a [FamilyFirmwareId],
        coefficients: &'a [f64],
    ) -> Self {
        let mut local = vec![0.0_f64; family.layout.total];
        for (position, &coord) in family.look_coords.iter().enumerate() {
            local[coord] = theta[family.start + position];
        }
        Self {
            problem,
            firmware_keys,
            coefficients,
            base: family.layout.look(&local),
            firmware: firmware_offsets(family, theta),
        }
    }

    fn build(&self, position: usize) -> ActiveLook {
        let key = &self.firmware_keys[position];
        let offset = self
            .firmware
            .iter()
            .find(|(id, _)| id == key)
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
        look = delta.apply(&look).unwrap_or(look);
        ActiveLook { look, tone_clamp }
    }
}

fn firmware_offsets(family: &FamilyBlock, theta: &[f64]) -> Vec<(FamilyFirmwareId, [f64; 2])> {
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
        if sample.observation.censored() {
            continue;
        }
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

    #[cfg(feature = "long-tests")]
    #[test]
    fn component_and_scalar_sandwich_agree_at_shared_endpoint() {
        let data = multi_body(&MultiBodyConfig {
            bodies: 1,
            look_families: 1,
            images_per_body: 3,
            samples_per_image: 40,
            exposure_modes: 1,
            wb_modes: 1,
            delta_sd: 0.0,
            exposure_sd: 0.0,
            wb_sd: 0.0,
            hint_sd: 0.0,
            ..MultiBodyConfig::default()
        });
        let input = data.body_data();
        let options = HierOptions {
            body_pin: super::super::BodyPin::Native(Vec::new()),
            ..HierOptions::default()
        };
        let state_indices = super::super::state_indices(&input.bodies);
        let body_states = [BodyState::initial(&input.bodies[0])];
        let realization_states = [RealizationState::initial(
            &input.bodies[0].realizations[0],
            data.clip_k,
        )];
        let groups = super::super::components(&input.bodies, &options.fit);
        let bindings = super::super::gauge_bindings(&input.bodies, &groups, &[], &[], &options.fit)
            .expect("component gauge");
        let gauges = vec![bindings[0].gauge.clone()];
        let designated = super::super::designated_bodies(&input.bodies, &gauges);
        let contributors = super::super::contributors_of(&input.bodies);
        let sigma = super::super::initial_sigma(&contributors);
        let id = input.families[0].target.family.clone();
        let layout = Layout::with_response(0, 0, contributors.len(), 0);
        let family_theta = std::collections::BTreeMap::from([(
            id.clone(),
            fit::look_theta(&layout, data.truth(&id).expect("truth")),
        )]);
        let lambdas = options.fit.initial_lambdas;
        let family_lambdas = std::collections::BTreeMap::from([(id.clone(), lambdas)]);
        let component = ComponentProblem::build(
            &input,
            &[0],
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
            &options,
            ResidualFrame::InputSupport,
        )
        .expect("component");
        let linear = component.linearize().expect("joint linearization");
        let inverse = component
            .uncertainty_inverse(&linear)
            .expect("joint inverse");
        let moments = component
            .probe_moments(&linear, &inverse, &designated, true)
            .expect("component moments");
        let family = &component.families[0];
        let block = &component.realizations[0];
        let images: Vec<_> = block
            .tags
            .iter()
            .map(|tag| {
                tag.image
                    .with_weights(tag.image.stage_weights.body(FitStage::Native))
            })
            .collect();
        let scalar_problem =
            Problem::new_with(&images, None, &options.fit).expect("scalar problem");
        let problem = &scalar_problem;
        let mut params =
            crate::layout::Params::initial(problem.layout.clone(), problem.contributors.len());
        for (position, &coordinate) in family.look_coords.iter().enumerate() {
            params.theta[coordinate] = component.theta[family.start + position];
        }
        for (i, slots) in block.image.iter().enumerate() {
            params.theta[problem.layout.image(i)]
                .copy_from_slice(&slots.map(|slot| component.theta[slot]));
        }
        for (i, id) in problem.contributors.iter().enumerate() {
            let slot = contributors
                .iter()
                .position(|candidate| candidate == id)
                .expect("contributor");
            params.theta[problem.layout.sigma_of(i)] = sigma[slot];
        }
        params.theta[problem.layout.clip] = component.theta[block.clip];
        // Drop the supplied rows when the shared capture-gauge builder adds the standalone WB means.
        let slots: std::collections::BTreeMap<_, _> = block
            .image
            .iter()
            .enumerate()
            .flat_map(|(i, slots)| slots.iter().copied().zip(problem.layout.image(i)))
            .collect();
        let gauge_rows = component
            .exposure_rows()
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(slot, weight)| (slots[&slot], weight))
                    .collect()
            })
            .collect();
        let scalar = fit::probe_uncertainty_at_shared_endpoint(
            problem,
            &params,
            &family.residual_free,
            gauge_rows,
            &lambdas,
            &options.fit,
        )
        .expect("scalar moments");
        for (index, (actual, expected)) in moments[&id].iter().zip(&scalar.probes).enumerate() {
            for a in 0..3 {
                if actual.masked[a] {
                    continue;
                }
                for b in 0..3 {
                    if actual.masked[b] {
                        continue;
                    }
                    let expected = expected.covariance[a][b];
                    assert!(
                        (actual.covariance[a][b] - expected).abs()
                            <= 1e-5 * expected.abs().max(1.0),
                        "probe {index} ({a},{b}): component {}, scalar {expected}",
                        actual.covariance[a][b]
                    );
                }
            }
        }
    }

    #[test]
    fn connected_capture_origins_remove_exposure_and_wb_null_directions() {
        let captures: Vec<_> = (0..5)
            .map(|i| CaptureBlock {
                id: None,
                slots: [3 + 3 * i, 4 + 3 * i, 5 + 3 * i],
                hint: 0.0,
                pin: None,
                exposure_offset: 0.0,
                aliases: Vec::new(),
            })
            .collect();
        let reference = [Some((0, 0)); 3];
        let free = [Some((1, 0)); 3];
        let split_reference = [Some((2, 0)); 3];
        let base = [
            CaptureObservation {
                capture: 0,
                family: 0,
                body: reference,
            },
            CaptureObservation {
                capture: 0,
                family: 1,
                body: reference,
            },
            CaptureObservation {
                capture: 1,
                family: 0,
                body: free,
            },
            CaptureObservation {
                capture: 2,
                family: 1,
                body: free,
            },
            CaptureObservation {
                capture: 3,
                family: 2,
                body: free,
            },
            CaptureObservation {
                capture: 4,
                family: 2,
                body: free,
            },
        ];
        let mut two_sets_share_reference = base.to_vec();
        two_sets_share_reference[5].body = reference;
        let mut split = base.to_vec();
        split[4].body = split_reference;
        split[5].body = split_reference;
        let mut overlapping = base.to_vec();
        overlapping.push(CaptureObservation {
            capture: 0,
            family: 0,
            body: free,
        });
        for observations in [base.to_vec(), two_sets_share_reference, split, overlapping] {
            let constraints = capture_constraints(&observations, 3, &captures, true);
            for channel in 0..3 {
                let rows: Vec<Vec<f64>> = constraints
                    .iter()
                    .filter(|constraint| constraint.row[0].0 % 3 == channel)
                    .map(|constraint| {
                        let mut row = vec![0.0; 9];
                        for &(index, weight) in &constraint.row {
                            row[4 + (index - 3) / 3] = weight;
                        }
                        row
                    })
                    .collect();
                let n = rows.len();
                let mut gram: Vec<_> = (0..n)
                    .flat_map(|i| {
                        let rows = &rows;
                        (0..n).map(move |j| crate::solve::dot(&rows[i], &rows[j]))
                    })
                    .collect();
                assert!(
                    crate::solve::factor_in_place(&mut gram, n),
                    "dependent constraints"
                );

                let mut hessian = [0.0; 81];
                let mut add = |row: &[f64]| {
                    for i in 0..9 {
                        for j in 0..9 {
                            hessian[i * 9 + j] += row[i] * row[j];
                        }
                    }
                };
                for observation in &observations {
                    let mut row = [0.0; 9];
                    row[0] = if observation.body == free { 1.0 } else { 0.0 };
                    row[1 + observation.family] = 1.0;
                    row[4 + observation.capture] = 1.0;
                    add(&row);
                }
                for row in rows {
                    add(&row);
                }
                assert!(
                    crate::solve::factor_in_place(&mut hessian, 9),
                    "unfixed channel {channel} gauge"
                );
                assert!((0..9).all(|i| hessian[i * 9 + i] > 1e-6));
            }
        }
    }

    #[test]
    fn family_pin_fixes_a_shared_capture_without_centering_new_captures() {
        let pin = crate::CaptureNuisance {
            id: crate::CaptureId::Image([1; 16]),
            exposure: 0.4,
            wb_log_r: 0.02,
            wb_log_b: -0.01,
            covariance: [[0.0; 3]; 3],
        };
        let captures = [
            CaptureBlock {
                id: Some(pin.id),
                slots: [0, 1, 2],
                hint: 0.0,
                pin: Some(pin),
                exposure_offset: 0.3,
                aliases: vec![CaptureAlias {
                    slots: [6, 7, 8],
                    exposure_offset: -0.2,
                }],
            },
            CaptureBlock {
                id: None,
                slots: [3, 4, 5],
                hint: 0.0,
                pin: None,
                exposure_offset: 0.0,
                aliases: Vec::new(),
            },
        ];
        let observations = [
            CaptureObservation {
                capture: 0,
                family: 0,
                body: [None; 3],
            },
            CaptureObservation {
                capture: 0,
                family: 0,
                body: [None; 3],
            },
            CaptureObservation {
                capture: 1,
                family: 0,
                body: [None; 3],
            },
        ];
        let constraints = capture_constraints(&observations, 1, &captures, true);
        let projector =
            fit::ExposureGauge::new(constraints.iter().map(|c| c.row.clone()).collect(), 9)
                .unwrap();
        let mut direction = [1.0; 9];
        projector.project(&mut direction);
        for &value in &direction[..3] {
            assert!(value.abs() < 1e-14);
        }
        assert_eq!(&direction[3..6], &[1.0; 3]);
        for &value in &direction[6..] {
            assert!(value.abs() < 1e-14);
        }
        let state = [
            pin.exposure + 0.3,
            pin.wb_log_r,
            pin.wb_log_b,
            1.2,
            -0.1,
            0.05,
            pin.exposure - 0.2,
            pin.wb_log_r,
            pin.wb_log_b,
        ];
        for constraint in constraints {
            let value: f64 = constraint.row.iter().map(|&(i, w)| w * state[i]).sum();
            assert!((value - constraint.target).abs() < 1e-14);
        }
    }

    #[test]
    fn a_tone_response_on_its_bound_linearizes_at_every_cache_budget() {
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
        let term = block.problem.terms[0]
            .iter()
            .find(|term| {
                term.component == looklab_model::realization::ResponseComponent::Tone
                    && term.feature == TONE_COEFS as u32
            })
            .expect("tone response");
        assert_eq!(term.phi, 1.0);
        assert_eq!(
            component.joint_bounds()[block.response[term.index]].map(|bound| bound.lower),
            Some(0.0)
        );
        theta[block.response[term.index]] = 0.0;
        assert!(component.objective(&theta).is_some());
        assert!(component.linearize_retained(&theta).is_ok());
        for budget in budgets {
            assert!(
                component.linearize_with_cache(&theta, budget).is_ok(),
                "cache budget {budget}"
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
        fixture_with_firmware(samples_per_image, model, 1)
    }

    fn fixture_with_firmware(
        samples_per_image: usize,
        model: Option<looklab_model::realization::ControlResponseModel>,
        firmware: usize,
    ) -> (ComponentProblem, Vec<f64>) {
        let data = multi_body(&MultiBodyConfig {
            seed: 0x51e2_0021,
            bodies: 3,
            images_per_body: 2,
            samples_per_image,
            noise_ucs: 0.35,
            exposure_modes: 2,
            wb_modes: 2,
            firmware,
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
        let fit_options = crate::FitOptions::default();
        let groups = super::super::components(&input.bodies, &fit_options);
        let bindings = super::super::gauge_bindings(&input.bodies, &groups, &[], &[], &fit_options)
            .expect("component gauges");
        let gauges: Vec<ComponentGauge> = bindings
            .iter()
            .map(|binding| binding.gauge.clone())
            .collect();
        let designated = super::super::designated_bodies(&input.bodies, &gauges);
        let contributors = super::super::contributors_of(&input.bodies);
        let sigma = super::super::initial_sigma(&contributors);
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
            ResidualFrame::InputSupport,
        )
        .expect("component problem");
        let theta = component.theta().to_vec();
        (component, theta)
    }

    #[test]
    fn reference_firmware_removes_the_family_tone_shift_null_direction() {
        let (component, theta) = fixture_with_firmware(12, None, 2);
        let sweep = component.sweep(&theta, true).expect("data rows");
        for family in &component.families {
            let c0 = family.look_joint[family.layout.tone_c0];
            let firmware: Vec<_> = family
                .firmware
                .iter()
                .map(|(_, range)| range[0] as u32)
                .collect();
            assert!(!firmware.is_empty());
            let mut h = [0.0; 4];
            for row in &sweep.rows {
                let mut a = [0.0; 3];
                let mut b = [0.0; 3];
                for &(column, derivative) in &row.columns {
                    if column == c0 {
                        a = derivative;
                    }
                    if firmware.contains(&column) {
                        for i in 0..3 {
                            b[i] += derivative[i];
                        }
                    }
                }
                h[0] += row.weight * dot3(a, a);
                h[1] += row.weight * dot3(a, b);
                h[2] += row.weight * dot3(b, a);
                h[3] += row.weight * dot3(b, b);
            }
            assert!(crate::solve::factor_in_place(&mut h, 2));
            assert!(h[3] > 1e-6, "a common tone offset remains a data null");
        }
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

    /// One joint step from `theta`, the linearization at the accepted state and its
    /// certificate, rendered bit-exactly.
    fn step_and_certificate(component: &ComponentProblem, theta: &[f64], budget: usize) -> String {
        let linear = component
            .linearize_with_cache(theta, budget)
            .expect("linearization");
        let mut radius = None;
        let mut positive_radius = None;
        let mut radius_memory = crate::fit::StepMemory::default();
        let mut gradient_scale = None;
        let mut cert_warm = None;
        let mut evaluations = 0usize;
        let mut remaining = 1.0e9;
        let mut raw_direction = vec![0.0; linear.raw_len];
        let mut raw_out = vec![0.0; linear.raw_len];
        let mut scratch = crate::predict::CurvatureScratch::default();
        let mut evaluate = |candidate: &[f64]| {
            Some(
                component
                    .objective(candidate)
                    .map_or((f64::INFINITY, false), |cost| (cost, true)),
            )
        };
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
            theta,
            component.joint_bounds(),
            0,
            0,
            linear.cost,
            &mut radius,
            &mut positive_radius,
            &mut radius_memory,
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
        let crate::fit::ComponentStepOutcome::Accepted { theta: next, .. } = &outcome else {
            panic!("no accepted component step: {outcome:?}");
        };
        let next = component
            .linearize_with_cache(next, budget)
            .expect("next linearization");
        let solve = crate::fit::JointSolve::new(&next.model, 0.0).expect("factor");
        let report = crate::fit::certified_bound(
            &next.model,
            &solve,
            &mut None,
            crate::types::CertificateOrigin::FinalStage,
        );
        let bits = |values: &[f64]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        format!(
            "{outcome:?} {:?} {:?} {report:?}",
            next.cost.to_bits(),
            bits(&next.model.rhs),
        )
    }

    #[test]
    fn concurrent_row_visits_reproduce_the_serial_step_and_certificate() {
        let (mut component, theta) = fixture_with_rows(16);
        let mut renderings = Vec::new();
        for threads in [1, 4] {
            Arc::get_mut(&mut component.definition)
                .expect("unshared definition")
                .options
                .threads = super::super::FitThreads::new(
                std::num::NonZeroUsize::new(threads).expect("nonzero thread count"),
            );
            renderings.push(
                [0, DERIVATIVE_CACHE_BYTES]
                    .map(|budget| step_and_certificate(&component, &theta, budget)),
            );
        }
        assert_eq!(renderings[0], renderings[1]);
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
                            .map(|sample| format!("{sample:?}"))
                            .collect::<Vec<_>>())
                        .collect::<Vec<_>>(),
                    reference
                        .pairs
                        .iter()
                        .map(|pairs| pairs
                            .iter()
                            .map(|sample| format!("{sample:?}"))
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
        let mut direction = direction(theta.len());
        linear.model.project_exposure(&mut direction);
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
            linear.model.project_exposure(&mut unit);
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
        let mut direction = direction(theta.len());
        let linear = component.linearize().expect("linearization");
        linear.model.project_exposure(&mut direction);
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
        linear.model.project_exposure(&mut product);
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

    /// An exposure-mode control's anchored tone response at an interior state, with every
    /// realized increment `s = β_k + D` and Look `β_k` off its bound.
    fn anchored_fixture() -> (ComponentProblem, Vec<f64>, Vec<(usize, usize)>) {
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .expect("schema");
        let sim = looklab_schema::SimKey::new("classic_chrome").expect("sim");
        let mut model =
            looklab_model::realization::ControlResponseModel::zeroed(&schema, 1, &sim, 1)
                .expect("model");
        let key = looklab_schema::ControlKey::new("dynamic_range").expect("key");
        let index = model
            .controls
            .iter()
            .position(|control| control.key == key)
            .expect("dynamic range");
        model.controls = vec![model.controls.swap_remove(index)];
        model.controls[0].values.truncate(1);
        model.wb.controls.clear();
        let (component, mut theta) = fixture_with_rows_and_model(4, Some(model));
        let pairs: Vec<(usize, usize)> = component
            .realizations
            .iter()
            .flat_map(|block| {
                block
                    .response
                    .iter()
                    .zip(&block.response_beta)
                    .filter_map(|(slot, beta)| beta.map(|beta| (*slot, beta)))
            })
            .collect();
        assert!(!pairs.is_empty());
        for (offset, (slot, beta)) in pairs.iter().enumerate() {
            theta[*beta] = theta[*beta].max(0.5);
            theta[*slot] = theta[*beta] + if offset % 2 == 0 { 0.3 } else { -0.2 };
        }
        (component, theta, pairs)
    }

    #[test]
    fn anchored_tone_responses_in_increment_coordinates_match_finite_differences() {
        let (component, theta, pairs) = anchored_fixture();
        let anchored = component.realizations.iter().any(|block| {
            block.problem.terms[0]
                .iter()
                .any(|term| looklab_model::realization::TONE_ANCHORED.contains(&term.feature))
        });
        assert!(anchored, "the control uses the anchored tone basis");
        let linear = component.linearize_at(&theta).expect("linearization");
        let step = 5e-6;
        let mut checked: Vec<Vec<f64>> = vec![direction(theta.len())];
        for (slot, beta) in &pairs {
            for index in [*slot, *beta] {
                let mut unit = vec![0.0; theta.len()];
                unit[index] = 1.0;
                checked.push(unit);
            }
        }
        let mut raw_direction = vec![0.0; linear.raw_len];
        let mut raw_out = vec![0.0; linear.raw_len];
        let mut scratch = crate::predict::CurvatureScratch::default();
        for direction in &mut checked {
            linear.model.project_exposure(direction);
            let plus = component
                .linearize_at(&shifted(&theta, step, direction))
                .expect("plus linearization");
            let minus = component
                .linearize_at(&shifted(&theta, -step, direction))
                .expect("minus linearization");
            let plus_wide = component
                .linearize_at(&shifted(&theta, 2.0 * step, direction))
                .expect("wide plus linearization");
            let minus_wide = component
                .linearize_at(&shifted(&theta, -2.0 * step, direction))
                .expect("wide minus linearization");
            let numeric = (plus.cost - minus.cost) / (2.0 * step);
            let analytic: f64 = linear
                .model
                .rhs
                .iter()
                .zip(direction.iter())
                .map(|(rhs, direction)| -rhs * direction)
                .sum();
            let scale = numeric.abs().max(analytic.abs()).max(1.0);
            assert!(
                (numeric - analytic).abs() / scale < 1e-5,
                "directional derivative {numeric:.12e} vs {analytic:.12e}"
            );
            let mut product = vec![0.0; theta.len()];
            assert!(linear.apply(
                direction,
                &mut product,
                &mut raw_direction,
                &mut raw_out,
                &mut scratch
            ));
            linear.model.project_exposure(&mut product);
            let mut worst = (0.0_f64, 0, 0.0, 0.0);
            for index in 0..theta.len() {
                let narrow = (plus.model.rhs[index] - minus.model.rhs[index]) / (2.0 * step);
                let wide =
                    (plus_wide.model.rhs[index] - minus_wide.model.rhs[index]) / (4.0 * step);
                let numeric = (4.0 * narrow - wide) / 3.0;
                let analytic = -product[index];
                let scale = numeric.abs().max(analytic.abs()).max(1.0);
                let error = (numeric - analytic).abs() / scale;
                if error > worst.0 {
                    worst = (error, index, numeric, analytic);
                }
            }
            assert!(worst.0 < 1e-4, "curvature mismatch {worst:?}");
        }
    }

    #[test]
    fn component_without_factorization_stalls_without_proposal_but_budget_does_not() {
        use crate::fit::{ComponentStepOutcome, JointSolve, StepMemory, component_attempts};
        use looklab_schema::{JointNoProposal, NoProposalReason};

        let (component, theta) = fixture();
        let linear = component.linearize_at(&theta).expect("linearization");
        let solve = JointSolve::new(&linear.model, 0.0).expect("factor");
        for (preconditioner, remaining, expected) in [
            (
                None,
                1.0e9,
                Some(NoProposalReason::FactorizationUnavailable),
            ),
            (Some(&solve), 0.0, None),
        ] {
            let mut evaluations = 17;
            let mut remaining_budget = remaining;
            let mut raw_direction = vec![0.0; linear.raw_len];
            let mut raw_out = vec![0.0; linear.raw_len];
            let mut scratch = crate::predict::CurvatureScratch::default();
            let outcome = component_attempts(
                &linear.model,
                &theta,
                component.joint_bounds(),
                2,
                8,
                linear.cost,
                &mut None,
                &mut None,
                &mut StepMemory::default(),
                &mut None,
                &mut None,
                &mut evaluations,
                &mut remaining_budget,
                component.samples(),
                1.0e9,
                preconditioner,
                &mut |_| panic!("unexpected objective trial"),
                &mut |direction, out| {
                    linear.apply(
                        direction,
                        out,
                        &mut raw_direction,
                        &mut raw_out,
                        &mut scratch,
                    )
                },
            );
            assert_eq!(evaluations, 17);
            assert_eq!(remaining_budget, remaining);
            match expected {
                Some(reason) => assert!(
                    matches!(outcome, ComponentStepOutcome::Stalled(actual) if actual == reason)
                ),
                None => assert!(matches!(outcome, ComponentStepOutcome::Budget)),
            }
            assert_eq!(
                outcome.no_proposal(2, 8, evaluations - 17),
                expected.map(|reason| JointNoProposal {
                    component: 2,
                    sweep: 8,
                    reason,
                })
            );
            assert_eq!(outcome.no_proposal(2, 8, 1), None);
        }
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
            let mut radius_memory = crate::fit::StepMemory::default();
            let mut gradient_scale = None;
            let mut cert_warm = None;
            let mut evaluations = 0usize;
            let mut remaining = 1.0e9;
            let mut raw_direction = vec![0.0; linear.raw_len];
            let mut raw_out = vec![0.0; linear.raw_len];
            let mut scratch = crate::predict::CurvatureScratch::default();
            let mut evaluate = |candidate: &[f64]| {
                Some(
                    component
                        .objective(candidate)
                        .map_or((f64::INFINITY, false), |cost| (cost, true)),
                )
            };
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
                component.joint_bounds(),
                0,
                0,
                initial_cost,
                &mut radius,
                &mut positive_radius,
                &mut radius_memory,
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
            assert_eq!(outcome.no_proposal(0, 0, evaluations), None);
            match outcome {
                crate::fit::ComponentStepOutcome::Accepted { theta, .. } => {
                    assert!(evaluations > 0);
                    let mut mode_offsets = std::collections::BTreeMap::new();
                    for block in &component.realizations {
                        for (slots, tag) in block.image.iter().zip(&block.tags) {
                            let offset = theta[slots[0]] - tag.image.exposure_hint.clamp(-8.0, 8.0);
                            if let BodyBlock::Free(body) = &component.bodies[block.body]
                                && body
                                    .xi
                                    .iter()
                                    .any(|(mode, _)| *mode == tag.image.exposure_mode)
                            {
                                mode_offsets
                                    .entry((block.body, tag.image.exposure_mode))
                                    .or_insert_with(Vec::new)
                                    .push(offset);
                            }
                        }
                    }
                    assert!(!mode_offsets.is_empty());
                    for offsets in mode_offsets.into_values() {
                        let mean = offsets.iter().sum::<f64>() / offsets.len() as f64;
                        assert!(mean.abs() < 1e-10, "calibration exposure mean {mean}");
                    }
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
        let sigma = super::super::initial_sigma(&contributors);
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
            ResidualFrame::InputSupport,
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
        let sigma = super::super::initial_sigma(&contributors);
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
        for block in &component.realizations {
            for (&original, slots) in block.active.iter().zip(&block.image) {
                states[block.state_index].nuisances[original][0] = theta[slots[0]];
            }
        }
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
            &std::collections::BTreeMap::new(),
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
