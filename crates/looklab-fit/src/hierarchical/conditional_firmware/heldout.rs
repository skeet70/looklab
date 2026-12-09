// SPDX-License-Identifier: AGPL-3.0-or-later
//! Unaided, training-only comparators on independently reserved native support.
use super::super::*;
use super::support::{Cell, MatchedSupport, heldout_support};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldoutUnestablished {
    InsufficientReserveSupport,
    ComparatorNotCertified,
    ComparatorInventoryMismatch,
    InvalidReservePrediction,
    BaselineMismatch,
    PrecisionNotAssessed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamIndependence {
    #[default]
    Unverified,
    KnownOverlap,
}

/// Signed differences are other minus reference in physical post-clip UCS (J', a', b').
/// Errors are prediction minus observation; absolute residuals are componentwise.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeldoutContrast {
    pub observed: [f64; 3],
    pub contrasted: [f64; 3],
    pub baseline: [f64; 3],
    pub contrasted_error: [f64; 3],
    pub baseline_error: [f64; 3],
    pub contrasted_absolute_residuals: [[f64; 3]; 2],
    pub baseline_absolute_residuals: [[f64; 3]; 2],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeldoutDifferential {
    /// Conservative unit counts per arm, reference first.
    pub train_counts: [usize; 2],
    pub reserve_candidates: [usize; 2],
    pub reserve_counts: [usize; 2],
    pub supported_cells: usize,
    pub unit_cell_counts: [usize; 2],
    /// Private conservative identities of the units contributing to the actual comparison.
    #[serde(default)]
    pub evaluated_units: [Vec<crate::HoldoutGroupId>; 2],
    #[serde(default)]
    pub upstream_independence: UpstreamIndependence,
    pub contrast: Option<HeldoutContrast>,
    pub reason: HeldoutUnestablished,
}

impl HeldoutDifferential {
    pub fn mark_upstream_overlap(&mut self, upstream: &BTreeSet<crate::HoldoutGroupId>) {
        if self
            .evaluated_units
            .iter()
            .flatten()
            .any(|unit| upstream.contains(unit))
        {
            self.upstream_independence = UpstreamIndependence::KnownOverlap;
        }
    }
}

pub(super) fn reserve_eligible(
    realization: &RealizationData,
    body_state: &BodyState,
    options: &HierOptions,
    reference: &FirmwareId,
    other: &FirmwareId,
    training: &MatchedSupport,
) -> Result<bool> {
    if !training.eligible() {
        return Ok(false);
    }
    let reserve = heldout_support(realization, body_state, options)?
        .matched_reserve(reference, other, training);
    if !reserve.eligible() {
        return Ok(false);
    }
    Ok(
        reserve_inventory(realization, body_state, options, reference, other, &reserve)?
            .0
            .iter()
            .all(|&count| count >= 2),
    )
}

/// Independently budgeted comparator. Never recursively asks for a local assessment.
/// Resume endpoints do not establish the original starting state, so do not compare them.
pub(super) fn prepare_baseline(
    input: &HierInput,
    options: &HierOptions,
    allowed: &BTreeMap<FirmwareId, [f64; 2]>,
    remaining: &mut f64,
) -> Result<Option<RealizationFit>> {
    let budget = *remaining;
    if !budget.is_finite() || budget <= 0.0 || options.resume.is_some() || !options.body_pin.fixed()
    {
        return Ok(None);
    }
    let mut input = input.clone();
    let mut comparator = options.clone();
    comparator.local_firmware.clear();
    comparator.resume = None;
    comparator.reserved_holdouts.clear();
    comparator.firmware.clear();
    comparator.fit.sweep_budget = budget.min(options.fit.sweep_budget);
    for body in &mut input.bodies {
        for realization in &mut body.realizations {
            let active: Vec<_> = native_images(realization)
                .into_iter()
                .filter(|&index| allowed.contains_key(&realization.images[index].firmware))
                .collect();
            if let Some(warm) = &mut realization.warm {
                if warm.nuisances.len() == realization.images.len() {
                    warm.nuisances = active.iter().map(|&i| warm.nuisances[i]).collect();
                } else {
                    warm.nuisances.clear();
                }
            }
            realization.images.retain(|tag| {
                tag.image.intent == ImageIntent::Native && allowed.contains_key(&tag.firmware)
            });
            comparator.firmware.extend(
                realization
                    .images
                    .iter()
                    .map(|tag| (realization.firmware_key(&tag.firmware), [0.0; 2])),
            );
        }
    }
    comparator.firmware.sort_by(|a, b| a.0.cmp(&b.0));
    comparator.firmware.dedup_by(|a, b| a.0 == b.0);
    let (fit, _, unused) =
        fit_realizations_native(&input, &comparator, scoped::NativeMode::Legacy, true)?;
    *remaining -= comparator.fit.sweep_budget - unused.max(0.0);
    let certified = fit.diagnostics.native_not_fitted.is_none()
        && fit
            .diagnostics
            .native_body_certificate
            .is_some_and(|report| report.certificate.is_certified_stationary());
    Ok(certified.then_some(fit))
}

#[derive(Clone, Copy, Default)]
struct Mean {
    weight: f64,
    values: [[f64; 3]; 5],
}
impl Mean {
    fn add(&mut self, values: [[f64; 3]; 5], weight: f64) {
        self.weight += weight;
        for (sum, value) in self.values.iter_mut().zip(values) {
            for channel in 0..3 {
                sum[channel] += weight * value[channel];
            }
        }
    }
    fn mean(&self) -> [[f64; 3]; 5] {
        self.values.map(|v| v.map(|x| x / self.weight))
    }
}

fn inventory_matches(
    realization: &RealizationData,
    state: &RealizationState,
    baseline: &RealizationResume,
) -> bool {
    let local = state
        .local_firmware
        .as_ref()
        .expect("conditional firmware owner");
    let native: Vec<_> = native_images(realization)
        .into_iter()
        .filter(|&index| {
            local
                .offsets
                .contains_key(&realization.images[index].firmware)
        })
        .collect();
    native.len() == baseline.pinned_look_exclusions.len()
        && native.iter().enumerate().all(|(index, &original)| {
            let candidate = state
                .pinned_look_exclusions
                .get(original)
                .and_then(Option::as_ref);
            let comparator = baseline
                .pinned_look_exclusions
                .get(index)
                .and_then(Option::as_ref);
            match (candidate, comparator) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.rows == b.rows
                        && a.record.unusable == b.record.unusable
                        && a.record.used == b.record.used
                }
                _ => false,
            }
        })
}

fn reserve_inventory(
    realization: &RealizationData,
    body_state: &BodyState,
    options: &HierOptions,
    reference: &FirmwareId,
    other: &FirmwareId,
    reserve: &MatchedSupport,
) -> Result<([usize; 2], usize, [usize; 2])> {
    let mut cells = BTreeMap::<Cell, [BTreeSet<crate::HoldoutGroupId>; 2]>::new();
    if let Some(entry) = options
        .reserved_holdouts
        .iter()
        .find(|r| r.realization == realization.id)
    {
        for tag in &entry.images {
            let arm = if &tag.firmware == reference {
                0
            } else if &tag.firmware == other {
                1
            } else {
                continue;
            };
            let Some(unit) = tag.image.holdout_group else {
                continue;
            };
            if !reserve
                .cells
                .values()
                .any(|cell| cell.units[arm].contains(&unit))
                || tag.image.intent != ImageIntent::Native
                || !scoped::has_native_mass(tag, &options.fit)
                || !body_state
                    .xi
                    .iter()
                    .any(|(mode, _)| *mode == tag.image.exposure_mode)
                || !body_state
                    .omega
                    .iter()
                    .any(|(mode, _)| *mode == tag.wb_mode)
            {
                continue;
            }
            let (problem, _) = heldout_problem(realization, tag, None, options)?;
            for sample in &problem.samples {
                if sample.informative
                    && sample.weight.is_finite()
                    && sample.weight > 0.0
                    && let Some(cell) = reserve.cell_for(tag, sample.rgb)
                {
                    cells.entry(cell.clone()).or_default()[arm].insert(unit);
                }
            }
        }
    }
    let mut units: [BTreeSet<_>; 2] = Default::default();
    let mut cell_count = 0;
    let mut unit_cell_counts = [0; 2];
    for arms in cells
        .values()
        .filter(|arms| arms.iter().all(|units| !units.is_empty()))
    {
        cell_count += 1;
        for arm in 0..2 {
            units[arm].extend(arms[arm].iter().copied());
            unit_cell_counts[arm] += arms[arm].len();
        }
    }
    Ok((
        units.each_ref().map(BTreeSet::len),
        cell_count,
        unit_cell_counts,
    ))
}

/// A reserved capture is initialized from its own EV hint and pinned body modes;
/// response coefficients and clip are learned on training images alone.
fn heldout_problem(
    realization: &RealizationData,
    tag: &HierImage,
    response: Option<&ControlResponseModel>,
    options: &HierOptions,
) -> Result<(Problem, Vec<f64>)> {
    let image = tag
        .image
        .with_weights(tag.image.stage_weights.body(FitStage::Native));
    let rows = [RowModel {
        group: 0,
        model: response.or(realization.model.as_ref()),
        clip_k: 0.0,
        firmware: [0.0; 2],
        eligible_transform: image.transform,
        eligible_hint: image.exposure_hint.clamp(-8.0, 8.0),
    }];
    let problem = Problem::new_with_rows(&[image], &rows, &options.fit)?;
    let mut params = Params::initial(problem.layout.clone(), problem.contributors.len());
    if let Some(model) = rows[0].model {
        fit::seed_response_params(&problem, &mut params, model);
    }
    let coefficients = params.theta[problem.layout.response.clone()].to_vec();
    Ok((problem, coefficients))
}

fn rendered(
    look: &Look,
    context: &ImageCtx,
    rgb: [f64; 3],
    clip: f64,
) -> Option<looklab_color::ucs::Ucs> {
    let camera = [rgb[0] * context.wb_r, rgb[1], rgb[2] * context.wb_b];
    let xyz = looklab_color::Xyz::from_array(
        context
            .transform
            .mul_vec(camera.map(|v| v * context.exposure_scale)),
    );
    let pre = look.eval(xyz);
    looklab_model::domain_penalty::check_published_inverse(pre).ok()?;
    let channels = crate::predict::output_channels(pre, context.space)
        .map(|v| looklab_model::soft_clip(v, clip));
    let result = looklab_model::solve::ucs_of_xyz(
        context
            .space
            .rgb_linear_to_xyz(looklab_color::Rgb::from_array(channels)),
    );
    [result.j, result.a, result.b]
        .iter()
        .all(|v| v.is_finite())
        .then_some(result)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assess_heldout(
    realization: &RealizationData,
    body_state: &BodyState,
    state: &RealizationState,
    look: &Look,
    reference: &FirmwareId,
    other: &FirmwareId,
    options: &HierOptions,
    training: &MatchedSupport,
    baseline: Option<&RealizationFit>,
) -> Result<HeldoutDifferential> {
    let reserve = heldout_support(realization, body_state, options)?
        .matched_reserve(reference, other, training);
    let mut report = HeldoutDifferential {
        train_counts: training.counts(),
        reserve_candidates: reserve.counts(),
        reserve_counts: [0; 2],
        supported_cells: 0,
        unit_cell_counts: [0; 2],
        evaluated_units: Default::default(),
        upstream_independence: UpstreamIndependence::Unverified,
        contrast: None,
        reason: HeldoutUnestablished::InsufficientReserveSupport,
    };
    if !training.eligible() || !reserve.eligible() {
        return Ok(report);
    }
    (
        report.reserve_counts,
        report.supported_cells,
        report.unit_cell_counts,
    ) = reserve_inventory(realization, body_state, options, reference, other, &reserve)?;
    if report.reserve_counts.iter().any(|&count| count < 2) {
        return Ok(report);
    }
    report.reason = HeldoutUnestablished::ComparatorNotCertified;
    let Some(baseline) = baseline else {
        return Ok(report);
    };
    let Some(comparator) = baseline
        .state
        .realizations
        .iter()
        .find(|r| r.id == realization.id && r.target == realization.target)
    else {
        return Ok(report);
    };
    if !inventory_matches(realization, state, comparator) {
        report.reason = HeldoutUnestablished::ComparatorInventoryMismatch;
        return Ok(report);
    }
    let Some(local) = &state.local_firmware else {
        return Ok(report);
    };
    let mut cells = BTreeMap::<Cell, [BTreeMap<crate::HoldoutGroupId, Mean>; 2]>::new();
    let Some(entry) = options
        .reserved_holdouts
        .iter()
        .find(|r| r.realization == realization.id)
    else {
        return Ok(report);
    };
    for tag in &entry.images {
        let arm = if &tag.firmware == reference {
            0
        } else if &tag.firmware == other {
            1
        } else {
            continue;
        };
        let Some(unit) = tag.image.holdout_group else {
            continue;
        };
        if !reserve
            .cells
            .values()
            .any(|cell| cell.units[arm].contains(&unit))
            || tag.image.intent != ImageIntent::Native
            || !scoped::has_native_mass(tag, &options.fit)
            || !body_state
                .xi
                .iter()
                .any(|(mode, _)| *mode == tag.image.exposure_mode)
            || !body_state
                .omega
                .iter()
                .any(|(mode, _)| *mode == tag.wb_mode)
        {
            continue;
        }
        if !local.offsets.contains_key(&tag.firmware) {
            continue;
        }
        let (candidate_rows, candidate_coeffs) =
            heldout_problem(realization, tag, state.response.as_ref(), options)?;
        let (baseline_rows, baseline_coeffs) = heldout_problem(
            realization,
            tag,
            comparator.state.response.as_ref(),
            options,
        )?;
        // Construct each trained response at the reserved setting using the same realization Look path.
        let mut held = realization.clone();
        held.images = vec![tag.clone()];
        let looks = BTreeMap::from([(realization.target.family.clone(), look.clone())]);
        let zero = BTreeMap::new();
        let mut cstate = state.clone();
        cstate.coefficients = candidate_coeffs;
        let mut bstate = RealizationState::from_warm(&comparator.state, &held);
        bstate.coefficients = baseline_coeffs;
        let cterms = &candidate_rows.terms[0];
        let bterms = &baseline_rows.terms[0];
        let (clook, cclamp) = realized_body_look(&held, 0, cterms, &cstate, &looks, &zero)?;
        let (blook, bclamp) = realized_body_look(&held, 0, bterms, &bstate, &looks, &zero)?;
        let nuisance = [tag.image.exposure_hint.clamp(-8.0, 8.0), 0.0, 0.0];
        let space = crate::problem::space_of(tag.image.samples.header().output_space);
        let cctx = body_image_context(
            tag,
            nuisance,
            cterms,
            &cstate.coefficients,
            body_state,
            space,
            cclamp,
        );
        let bctx = body_image_context(
            tag,
            nuisance,
            bterms,
            &bstate.coefficients,
            body_state,
            space,
            bclamp,
        );
        for sample in &candidate_rows.samples {
            if !sample.informative || !sample.weight.is_finite() || sample.weight <= 0.0 {
                continue;
            }
            let Some(cell) = reserve.cell_for(tag, sample.rgb) else {
                continue;
            };
            let cp = rendered(&clook, &cctx, sample.rgb, cstate.clip);
            let bp = rendered(&blook, &bctx, sample.rgb, bstate.clip);
            let (Some(cp), Some(bp)) = (cp, bp) else {
                report.reason = HeldoutUnestablished::InvalidReservePrediction;
                return Ok(report);
            };
            let observed = [
                sample.target.ucs.j,
                sample.target.ucs.a,
                sample.target.ucs.b,
            ];
            let candidate = [cp.j, cp.a, cp.b];
            let baseline = [bp.j, bp.a, bp.b];
            let abs = |p: [f64; 3]| core::array::from_fn(|i| (p[i] - observed[i]).abs());
            cells.entry(cell.clone()).or_default()[arm]
                .entry(unit)
                .or_default()
                .add(
                    [observed, candidate, baseline, abs(candidate), abs(baseline)],
                    sample.weight,
                );
        }
    }
    report.supported_cells = 0;
    report.unit_cell_counts = [0; 2];
    let mut units: [BTreeSet<_>; 2] = Default::default();
    let mut means = [Mean::default(); 2];
    for arms in cells
        .values()
        .filter(|arms| arms.iter().all(|units| !units.is_empty()))
    {
        report.supported_cells += 1;
        for arm in 0..2 {
            let mut cell_mean = Mean::default();
            for (&unit, mean) in &arms[arm] {
                units[arm].insert(unit);
                cell_mean.add(mean.mean(), 1.0);
                report.unit_cell_counts[arm] += 1;
            }
            means[arm].add(cell_mean.mean(), 1.0);
        }
    }
    report.reserve_counts = units.each_ref().map(BTreeSet::len);
    if report.reserve_counts.iter().any(|&count| count < 2) {
        report.reason = HeldoutUnestablished::InsufficientReserveSupport;
        return Ok(report);
    }
    report.evaluated_units = units.map(|arm| arm.into_iter().collect());
    let [a, b] = means.map(|m| m.mean());
    let diff = |index: usize| core::array::from_fn(|i| b[index][i] - a[index][i]);
    let observed = diff(0);
    let contrasted = diff(1);
    let baseline = diff(2);
    let contrast = HeldoutContrast {
        observed,
        contrasted,
        baseline,
        contrasted_error: core::array::from_fn(|i| contrasted[i] - observed[i]),
        baseline_error: core::array::from_fn(|i| baseline[i] - observed[i]),
        contrasted_absolute_residuals: [a[3], b[3]],
        baseline_absolute_residuals: [a[4], b[4]],
    };
    report.reason = differential_reason(&contrast);
    report.contrast = Some(contrast);
    Ok(report)
}

fn differential_reason(contrast: &HeldoutContrast) -> HeldoutUnestablished {
    let absolute = |arms: [[f64; 3]; 2]| arms.iter().flatten().sum::<f64>();
    let squared = |error: [f64; 3]| error.iter().map(|v| v * v).sum::<f64>();
    if absolute(contrast.contrasted_absolute_residuals)
        < absolute(contrast.baseline_absolute_residuals)
        && squared(contrast.contrasted_error) >= squared(contrast.baseline_error)
    {
        HeldoutUnestablished::BaselineMismatch
    } else {
        HeldoutUnestablished::PrecisionNotAssessed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn improving_absolute_prediction_is_not_evidence_of_firmware_contrast() {
        let mut contrast = HeldoutContrast {
            observed: [0.0; 3],
            contrasted: [1.0, 0.0, 0.0],
            baseline: [0.0; 3],
            contrasted_error: [1.0, 0.0, 0.0],
            baseline_error: [0.0; 3],
            contrasted_absolute_residuals: [[0.5, 0.0, 0.0]; 2],
            baseline_absolute_residuals: [[1.5, 0.0, 0.0]; 2],
        };
        assert_eq!(
            differential_reason(&contrast),
            HeldoutUnestablished::BaselineMismatch
        );
        contrast.observed = [1.0, 0.0, 0.0];
        contrast.contrasted_error = [0.0; 3];
        contrast.baseline_error = [-1.0, 0.0, 0.0];
        assert_eq!(
            differential_reason(&contrast),
            HeldoutUnestablished::PrecisionNotAssessed
        );
    }
}
