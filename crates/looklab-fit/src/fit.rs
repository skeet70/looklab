// SPDX-License-Identifier: AGPL-3.0-or-later
//! Staged Gauss-Newton/Levenberg-Marquardt with block solves and per-stage GCV.

use std::borrow::Cow;
use std::rc::Rc;

use looklab_model::basis::{CORE_TERMS, RESIDUAL_COEFS, S_COEFS, TONE_COEFS, VOLUME_COEFS};
use looklab_model::domain_penalty::DOMAIN_AXES;
use looklab_model::realization::{
    ControlResponseModel, ControlValue, LayerKind, ResponseComponent, ResponseParamId,
};
use looklab_schema::{
    Control, ControlDefault, ControlSchema, JointNoProposal, NoProposalReason, ScalarValue,
    Tolerated,
};

use crate::basis;
use crate::density;
use crate::layout::{BlockKind, Layout, NUISANCE_PER_IMAGE, Params, clip_coordinate};
use crate::model_error::{apply_model_error, estimate_model_error};
use crate::observation::SigmaSample;
use crate::outlier;
use crate::predict::Layer;
use crate::problem::{
    ActiveColumns, BlockAcc, HessianBanks, HessianRow, HessianRows, IntentFilter, PassOutput,
    Problem, ResidualSample, RowModel,
};
use crate::solve::{factor_in_place, select_lambda, select_lambda_diagonal, solve_in_place};
use crate::types::{
    CertificateOrigin, CertificateTermination, CertificateWork, ContributorId, ControlResponseFit,
    Diagnostics, ExcludeReason, ExcludedImage, ExposureOffset, FinalStageState, FitError, FitImage,
    FitOptions, FitResult, FitState, FitStateGeneration, ImageIntent, ImageNuisances, Nats,
    PLATEAU_SAMPLES, PlateauHistory, PlateauObjective, PreviousSupport, ProbeUncertainty,
    Realization, RefinementCurvature, Result, SampleEvaluations, SampleExclusion, StageLambdas,
    StationarityBounds, StationarityCertificate, StationarityReport, Verdict,
};
use crate::uncertainty;

pub(crate) mod endpoint;
pub(crate) mod ordinary_rows;
mod radius;
pub(crate) mod residual_rows;
mod row_source;
mod tone_increments;

pub(crate) use radius::StepMemory;
use radius::{RadiusEvidence, RadiusMemory};
use tone_increments::ToneIncrements;

#[allow(clippy::too_many_arguments)]
pub(crate) fn streamed_pass(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
    blocks: &mut [BlockAcc],
    want_residuals: bool,
    want_per_image: bool,
    neutral_only: bool,
    intents: IntentFilter,
    rows: HessianRows,
    curvature: crate::problem::CurvatureMode,
) -> PassOutput {
    use crate::problem::CurvatureMode;
    let capacity = if matches!(rows, HessianRows::All) {
        problem.samples.len()
    } else {
        problem.hessian.len()
    };
    let mut samples = Vec::with_capacity(capacity);
    let mut image_samples: Vec<Vec<usize>> =
        (0..problem.images.len()).map(|_| Vec::new()).collect();
    let residual_active = blocks.iter().any(|block| block.kind == BlockKind::Residual);
    let mut diagonal = if residual_active {
        vec![0.0; RESIDUAL_COEFS]
    } else {
        Vec::new()
    };
    let mut support = if residual_active {
        vec![0.0; RESIDUAL_COEFS]
    } else {
        Vec::new()
    };
    let mut analytic_rows = 0;
    let mut sink = |row: crate::problem::FrozenRow| {
        samples.push(row.sample_index);
        image_samples[problem.samples[row.sample_index].image as usize].push(row.sample_index);
        analytic_rows += usize::from(row.row.curvature.is_some());
        if let Some(sample) = &row.residual {
            add_residual_diagonal(sample, &mut diagonal);
            add_residual_support(sample, &mut support);
        }
    };
    let mut pass = match curvature {
        CurvatureMode::Analytic => problem.pass_with_analytic_row_sink(
            params,
            active,
            blocks,
            want_residuals,
            want_per_image,
            neutral_only,
            intents,
            rows,
            &mut sink,
        ),
        CurvatureMode::GaussNewton => problem.pass_with_row_sink(
            params,
            active,
            blocks,
            want_residuals,
            want_per_image,
            neutral_only,
            intents,
            true,
            matches!(rows, HessianRows::All),
            &mut sink,
        ),
    };
    if !pass.infeasible && pass.cost.is_finite() {
        let frozen = problem.freeze_rows(
            params,
            blocks,
            crate::problem::FrozenRowRequest {
                active,
                neutral_only,
                intents,
                rows,
                curvature,
            },
        );
        pass.source = Some(Rc::new(ordinary_rows::OrdinaryRows::new(
            frozen,
            samples,
            image_samples,
            diagonal,
            support,
            analytic_rows,
            problem.cache_budget(),
        )));
    }
    pass
}

/// Keeps residual projections under the coupled fit's shared byte allowance.
#[allow(clippy::too_many_arguments)]
pub(crate) fn residual_pass(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
    blocks: &mut [BlockAcc],
    want_residuals: bool,
    want_per_image: bool,
    neutral_only: bool,
    intents: IntentFilter,
    rows: HessianRows,
) -> PassOutput {
    let residual_active = blocks.iter().any(|block| block.kind == BlockKind::Residual);
    let mut builder = residual_active
        .then(|| residual_rows::Builder::new(problem, params, active, neutral_only, intents, rows));
    let mut pass = {
        let mut sink = |index: usize, sample: ResidualSample| {
            if let Some(builder) = builder.as_mut() {
                builder.push(index, sample);
            }
        };
        problem.pass_with_residual_sink(
            params,
            active,
            blocks,
            want_residuals,
            want_per_image,
            neutral_only,
            intents,
            matches!(rows, HessianRows::All),
            &mut sink,
        )
    };
    if let Some(builder) = builder
        && !pass.infeasible
        && pass.cost.is_finite()
    {
        pass.residual_source = Some(Rc::new(builder.finish()));
    }
    pass
}

pub(crate) enum ResidualSamples<'a> {
    /// A retaining pass's owned samples (raw reference entry points and tests).
    Slice(&'a [ResidualSample]),
    Ordinary(&'a ordinary_rows::OrdinaryRows),
    Residual(&'a residual_rows::ResidualRows),
}

impl<'a> ResidualSamples<'a> {
    pub(crate) fn from_pass(pass: &'a PassOutput) -> Self {
        match (pass.residual_source.as_deref(), pass.source.as_deref()) {
            (Some(source), _) => Self::Residual(source),
            (None, Some(source)) => Self::Ordinary(source),
            (None, None) => Self::Slice(&pass.residual_samples),
        }
    }

    /// Preserves selected order and stops on the first evaluator or visitor failure.
    pub(crate) fn visit(&self, visitor: &mut dyn FnMut(&ResidualSample) -> bool) -> bool {
        match self {
            Self::Slice(samples) => {
                for sample in *samples {
                    if !visitor(sample) {
                        return false;
                    }
                }
                true
            }
            Self::Ordinary(source) => source.visit_residual(visitor).is_ok(),
            Self::Residual(source) => source.visit(visitor),
        }
    }

    /// Gauss-Newton diagonal, including domain-penalty curvature.
    fn diagonal(&self) -> Cow<'_, [f64]> {
        match self {
            Self::Slice(samples) => Cow::Owned(residual_diagonal(samples)),
            Self::Ordinary(source) if !source.diagonal().is_empty() => {
                Cow::Borrowed(source.diagonal())
            }
            Self::Ordinary(_) => Cow::Owned(vec![0.0_f64; RESIDUAL_COEFS]),
            Self::Residual(source) => Cow::Borrowed(source.diagonal()),
        }
    }

    /// Support is independent of the penalty-inclusive diagonal.
    fn mask(self) -> Cow<'a, ResidualMask> {
        match self {
            Self::Slice(samples) => Cow::Owned(ResidualMask::from_samples(samples)),
            Self::Ordinary(source) => match source.residual_mask() {
                Some(mask) => Cow::Borrowed(mask),
                None => Cow::Owned(ResidualMask::empty()),
            },
            Self::Residual(source) => Cow::Borrowed(source.residual_mask()),
        }
    }

    /// Release after the final contraction; later visits regenerate the captured state.
    #[cfg(test)]
    pub(crate) fn release_cache(&self) {
        if let Self::Residual(source) = self {
            source.release_cache();
        }
    }
}

const RESIDUAL_NODES: usize = RESIDUAL_COEFS / 3;
const RESIDUAL_GRID: usize = 17;
const STEP_RADIUS: f64 = 2.0;

const STATIONARY_GRADIENT: f64 = 1e-3;
pub(crate) const STATIONARY_DECREMENT_NATS: f64 = 1e-3;
/// Log-sigma search interval used by [`update_sigma`].
const SIGMA_RANGE: f64 = 6.0;
/// Bisection steps in the log-sigma root search.
const SIGMA_BRACKET_STEPS: usize = 48;

struct Stage {
    blocks: &'static [BlockKind],
    intents: IntentFilter,
    active: ActiveColumns,
    neutral: bool,
    sweeps: usize,
    gcv: bool,
    /// Stage runs to convergence up to `FitOptions::max_sweeps` instead of a fixed count.
    converge: bool,
}

const STAGES: [Stage; 5] = [
    Stage {
        intents: IntentFilter::NativeOnly,
        blocks: &[BlockKind::Tone],
        active: ActiveColumns {
            image: true,
            mode: true,
            wb: true,
            clip: false,
            response: false,
        },
        neutral: true,
        sweeps: 6,
        converge: false,
        gcv: true,
    },
    Stage {
        intents: IntentFilter::NativeOnly,
        blocks: &[
            BlockKind::Tone,
            BlockKind::Tint,
            BlockKind::ResponseTone,
            BlockKind::ResponseTint,
        ],
        active: ActiveColumns::ALL,
        neutral: false,
        sweeps: 4,
        converge: false,
        gcv: true,
    },
    Stage {
        intents: IntentFilter::NativeOnly,
        blocks: &[
            BlockKind::Tone,
            BlockKind::Tint,
            BlockKind::G,
            BlockKind::R,
            BlockKind::Lambda,
            BlockKind::ResponseTone,
            BlockKind::ResponseTint,
            BlockKind::ResponseChroma,
            BlockKind::ResponseHue,
            BlockKind::ResponseLightness,
            BlockKind::ResponseWb,
        ],
        active: ActiveColumns::ALL,
        neutral: false,
        sweeps: 2,
        converge: false,
        gcv: true,
    },
    Stage {
        intents: IntentFilter::NativeOnly,
        blocks: &[
            BlockKind::Tone,
            BlockKind::Residual,
            BlockKind::ResponseTone,
            BlockKind::ResponseTint,
            BlockKind::ResponseChroma,
            BlockKind::ResponseHue,
            BlockKind::ResponseLightness,
            BlockKind::ResponseWb,
        ],
        active: ActiveColumns::ALL,
        neutral: false,
        sweeps: 3,
        converge: false,
        gcv: true,
    },
    Stage {
        intents: IntentFilter::NativeOnly,
        blocks: &[
            BlockKind::Tone,
            BlockKind::Tint,
            BlockKind::G,
            BlockKind::R,
            BlockKind::Lambda,
            BlockKind::Residual,
            BlockKind::ResponseTone,
            BlockKind::ResponseTint,
            BlockKind::ResponseChroma,
            BlockKind::ResponseHue,
            BlockKind::ResponseLightness,
            BlockKind::ResponseWb,
        ],
        active: ActiveColumns::ALL,
        neutral: false,
        sweeps: 3,
        converge: true,
        gcv: false,
    },
];

const RECIPE_STAGE: Stage = Stage {
    blocks: &[
        BlockKind::Nuisance,
        BlockKind::ResponseTone,
        BlockKind::ResponseTint,
        BlockKind::ResponseChroma,
        BlockKind::ResponseHue,
        BlockKind::ResponseLightness,
        BlockKind::ResponseWb,
    ],
    intents: IntentFilter::All,
    active: ActiveColumns {
        mode: false,
        ..ActiveColumns::ALL
    },
    neutral: false,
    sweeps: 1,
    gcv: false,
    converge: true,
};

fn subsample_images(images: &[FitImage], limit: usize) -> Vec<FitImage> {
    images
        .iter()
        .map(|image| {
            let n = image.samples.n().min(limit);
            if n == image.samples.n() {
                return image.clone();
            }
            let mut header = image.samples.header().clone();
            header.n = n as u32;
            let samples = looklab_samples::SampleSet::new(
                header,
                image.samples.in_rgb()[..n].to_vec(),
                image.samples.out_rgb()[..n].to_vec(),
                image.samples.density_w()[..n].to_vec(),
                image.samples.flags()[..n].to_vec(),
            )
            .unwrap_or_else(|_| unreachable!("a subset of a valid sample set is valid"));
            let mut out = image.clone();
            out.samples = samples.into();
            if let Some(trust) = &image.sample_trust
                && trust.len() > n
            {
                out.sample_trust = Some(trust[..n].into());
            }
            out
        })
        .collect()
}

fn accepted(previous: f64, cost: f64) -> bool {
    cost.is_finite() && cost <= previous + 1e-12 * previous.abs().max(1.0)
}

pub(crate) fn converged(recent: &[f64]) -> bool {
    if recent.len() < PLATEAU_SAMPLES {
        return false;
    }
    let oldest = recent[0];
    let newest = recent[recent.len() - 1];
    (oldest - newest).abs() <= 1e-3 * oldest.abs().max(1.0)
}

/// Objective identity a checkpointed plateau history must match to resume.
fn plateau_objective(
    problem: &Problem,
    params: &Params,
    lambdas: &StageLambdas,
    stage: usize,
    options: &FitOptions,
) -> PlateauObjective {
    PlateauObjective {
        stage,
        residual: options.fit_residual,
        lambdas: *lambdas,
        sigma: problem
            .contributors
            .iter()
            .enumerate()
            .map(|(index, _)| params.theta[params.layout.sigma_of(index)])
            .collect(),
        samples: problem.samples.len(),
        excluded: problem.excluded_samples,
    }
}

fn current_resume(resume: Option<&FitState>) -> Option<&FitState> {
    resume.filter(|state| state.generation == FitStateGeneration::CURRENT)
}

/// Accepted-state samples, or empty when the checkpoint objective differs.
fn resume_history(state: &FitState, objective: &PlateauObjective) -> Vec<f64> {
    if state.plateau.compatible(objective) {
        state
            .plateau
            .samples()
            .iter()
            .map(|sample| sample.get())
            .collect()
    } else {
        Vec::new()
    }
}

/// Checkpoint carrying the live plateau samples under the objective they belong to.
#[allow(clippy::too_many_arguments)]
fn checkpoint_state(
    problem: &Problem,
    params: &Params,
    lambdas: StageLambdas,
    stage: usize,
    sweep: usize,
    damping: f64,
    options: &FitOptions,
    mask: &ResidualMask,
    recent: &[f64],
    pending: bool,
) -> FitState {
    FitState {
        generation: FitStateGeneration::CURRENT,
        theta: params.theta.clone(),
        residual_mask: mask.free().to_vec(),
        lambdas,
        stage,
        sweep,
        damping,
        trust_radius: None,
        positive_trust_radius: None,
        converged: false,
        plateau: PlateauHistory::snapshot(
            recent,
            pending,
            plateau_objective(problem, params, &lambdas, stage, options),
        ),
    }
}

fn sync_checkpoint_params(state: &mut Option<FitState>, params: &Params) {
    if let Some(state) = state.as_mut().filter(|state| state.theta != params.theta) {
        state.theta.clone_from(&params.theta);
        state.plateau = PlateauHistory::default();
    }
}

pub(crate) fn fit_diag() -> bool {
    std::env::var_os("LOOKLAB_FIT_DIAG").is_some()
}

/// Diagnostic line for a conditional Look-only certificate; `label` names its source.
fn print_look_certificate(label: &str, report: &StationarityReport) {
    let (verdict, kind) = match report.certificate {
        StationarityCertificate::CertifiedStationary { .. } => ("stationary", "upper"),
        StationarityCertificate::CertifiedNonstationary { .. } => ("nonstationary", "lower"),
        StationarityCertificate::Unresolved { .. } => ("unresolved", "none"),
    };
    let termination = match report.certificate {
        StationarityCertificate::Unresolved { termination } => termination.label(),
        _ => "resolved",
    };
    let (lower, upper) = report.bounds.map_or((f64::NAN, f64::NAN), |bounds| {
        (bounds.lower.get(), bounds.upper.get())
    });
    let work = report.work.map_or_else(
        || "none".to_string(),
        |work| {
            format!(
                "iterations {} residual {:.3e} dim {} residual_coords {}",
                work.iterations,
                work.relative_residual.unwrap_or(f64::NAN),
                work.dim,
                work.residual_coordinates
            )
        },
    );
    eprintln!(
        "lookfit certificate {label} verdict {verdict} kind {kind} termination {termination} lower {lower:.9e} upper {upper:.9e} origin {:?} work {work}",
        report.origin
    );
}

pub(crate) fn filter_spatial(
    images: &[FitImage],
    schema: &ControlSchema,
    epoch: u32,
) -> Result<(Vec<FitImage>, Vec<ExcludedImage>)> {
    let epoch_schema = schema
        .epochs
        .iter()
        .find(|entry| entry.id == epoch)
        .ok_or_else(|| crate::types::FitError::Schema(format!("epoch {epoch} is not declared")))?;
    let spatial: Vec<&Control> = epoch_schema
        .controls
        .iter()
        .filter(|control| control.spatial)
        .collect();
    let mut kept = Vec::with_capacity(images.len());
    let mut excluded = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let mut reason = None;
        for control in &spatial {
            let value = image
                .settings
                .get(&control.key)
                .cloned()
                .unwrap_or_else(|| control_value(control));
            if !tolerated(control, &value) {
                reason = Some(ExcludeReason::SpatialControl {
                    key: control.key.clone(),
                });
                break;
            }
        }
        match reason {
            Some(reason) => excluded.push(ExcludedImage { index, reason }),
            None => {
                let mut image = image.clone();
                if let Some(mode) = epoch_schema
                    .exposure_modes
                    .get(image.exposure_mode.0 as usize)
                {
                    image.nominal_mode_offset = mode.nominal_offset_ev;
                }
                kept.push(image);
            }
        }
    }
    Ok((kept, excluded))
}

fn control_value(control: &Control) -> looklab_model::realization::ControlValue {
    use looklab_model::realization::ControlValue;
    match &control.default {
        ControlDefault::Number(number) => ControlValue::Step(
            control
                .step
                .as_ref()
                .and_then(|step| number.div_exact(step))
                .unwrap_or(0),
        ),
        ControlDefault::Enum(value) => ControlValue::Enum(value.clone()),
        ControlDefault::Bool(value) => ControlValue::Bool(*value),
    }
}

fn tolerated(control: &Control, value: &looklab_model::realization::ControlValue) -> bool {
    use looklab_model::realization::ControlValue;
    let default = control_value(control);
    let allowed = match &control.tolerated {
        Some(Tolerated::Any) => return true,
        Some(Tolerated::Values(values)) => values.clone(),
        None => Vec::new(),
    };
    let scalar = match value {
        ControlValue::Step(index) => {
            let number = control
                .step
                .as_ref()
                .and_then(|step| step.checked_mul_i64(*index));
            match number {
                Some(number) => ScalarValue::Number(number),
                None => return false,
            }
        }
        ControlValue::Enum(name) => ScalarValue::Text(name.as_str().to_string()),
        ControlValue::Bool(value) => ScalarValue::Bool(*value),
    };
    if value == &default {
        return true;
    }
    allowed.contains(&scalar)
}

pub(crate) fn run(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
) -> Result<FitResult> {
    run_with(images, options, model, Vec::new())
}

pub(crate) fn run_with(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
    excluded: Vec<ExcludedImage>,
) -> Result<FitResult> {
    run_inner(
        images,
        options,
        model,
        excluded,
        None,
        true,
        None,
        None,
        FitMode::Main,
        None,
    )
    .map(|(result, _)| result)
}

pub(crate) fn run_with_history(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
    excluded: Vec<ExcludedImage>,
    previous: Option<&PreviousSupport>,
) -> Result<FitResult> {
    run_inner(
        images,
        options,
        model,
        excluded,
        None,
        true,
        previous,
        None,
        FitMode::Main,
        None,
    )
    .map(|(result, _)| result)
}

pub(crate) fn run_with_history_resumable(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
    excluded: Vec<ExcludedImage>,
    previous: Option<&PreviousSupport>,
    resume: Option<&FitState>,
) -> Result<(FitResult, Option<FitState>)> {
    run_inner(
        images,
        options,
        model,
        excluded,
        None,
        true,
        previous,
        resume,
        FitMode::Main,
        None,
    )
}

pub(crate) fn run_scoring(
    images: &[FitImage],
    options: &FitOptions,
    model: ControlResponseModel,
    excluded: Vec<ExcludedImage>,
) -> Result<FitResult> {
    run_inner(
        images,
        options,
        Some(model),
        excluded,
        None,
        false,
        None,
        None,
        FitMode::Main,
        None,
    )
    .map(|(result, _)| result)
}

fn run_reference(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<&ControlResponseModel>,
) -> Result<FitResult> {
    let exposure_model = model.map(|model| {
        let mut model = model.clone();
        model.controls.clear();
        model.interactions.clear();
        model.wb.controls.clear();
        model
    });
    run_inner(
        images,
        options,
        exposure_model,
        Vec::new(),
        None,
        false,
        None,
        None,
        FitMode::Reference,
        None,
    )
    .map(|(result, _)| result)
}

/// Result of a conditional Look-only solve.
#[derive(Clone)]
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct LookOnlyResult {
    pub look: looklab_model::Look,
    pub probes: ProbeUncertainty,
    pub density: crate::types::Density,
    pub clip_k: f64,
    pub evaluations: usize,
    /// Full solver state of the conditional block, for subject-bound resume.
    pub theta: Vec<f64>,
    pub lambdas: StageLambdas,
    /// Final-refinement state, carried only when the visit certified.
    pub final_state: Option<FinalStageState>,
    #[cfg_attr(feature = "replay", serde(default))]
    pub certificate: Option<StationarityReport>,
}

/// Whether a Look-only solve computes its published probe uncertainty now or hands
/// the inputs to the caller.
pub(crate) enum ProbeRequest<'a> {
    Compute,
    Defer(&'a mut Option<DeferredProbes>),
}

/// Final state of a Look-only solve, retained to compute its probes once.
#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct DeferredProbes {
    problem: Problem,
    params: Params,
    lambdas: StageLambdas,
}

impl DeferredProbes {
    /// Probe uncertainty of the retained state, the same call the solve would have made.
    pub(crate) fn compute(
        mut self,
        previous: Option<&PreviousSupport>,
        options: &FitOptions,
        reference: Option<looklab_model::OutputPin>,
    ) -> Result<ProbeUncertainty> {
        if let Some(pin) = reference {
            self.params.theta[self.params.layout.clip] = crate::layout::clip_coordinate(pin.clip_k);
        }
        look_only_probes(
            &self.problem,
            &self.params,
            &self.lambdas,
            previous,
            options,
            None,
            reference.map(|pin| pin.space()),
        )
        .map(|(probes, _, _)| probes)
    }
}

/// Diagnostic: the conditional Look objective and its sample term at a supplied state.
#[allow(clippy::too_many_arguments)]
pub(crate) fn diag_look_cost(
    images: &[FitImage],
    options: &FitOptions,
    look: Option<&looklab_model::Look>,
    clip_k: f64,
    rows: &[RowModel<'_>],
    theta: Option<&[f64]>,
    initial_nuisances: Option<&[[f64; 3]]>,
    lambdas: StageLambdas,
    sigma: &[(ContributorId, f64)],
) -> Result<(f64, f64)> {
    let problem = Problem::new_with_rows(images, rows, options)?;
    let params = seed_look_only_params(
        &problem,
        options,
        look,
        clip_k,
        rows,
        theta,
        initial_nuisances,
        sigma,
    )?;
    let active = ActiveColumns {
        image: false,
        mode: false,
        wb: false,
        clip: false,
        response: false,
    };
    let kinds: Vec<BlockKind> = STAGES[4]
        .blocks
        .iter()
        .copied()
        .filter(|kind| !is_response_kind(*kind))
        .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
        .collect();
    let mut blocks: Vec<BlockAcc> = kinds
        .iter()
        .map(|kind| make_block(&problem, *kind, active))
        .collect();
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(&problem, block))
        .collect();
    let pass = problem.pass(
        &params,
        active,
        &mut blocks,
        false,
        false,
        false,
        IntentFilter::NativeOnly,
    );
    let sample = pass.cost;
    Ok((
        sample + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options),
        sample,
    ))
}

/// Seed the conditional Look solve from a warm Look, the live row context and the frozen scales.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seed_look_only_params(
    problem: &Problem,
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    clip_k: f64,
    rows: &[RowModel<'_>],
    initial_theta: Option<&[f64]>,
    initial_nuisances: Option<&[[f64; 3]]>,
    sigma: &[(ContributorId, f64)],
) -> Result<Params> {
    let layout = problem.layout.clone();
    let mut params = match initial {
        Some(look) => params_from_look(problem, look),
        None => initial_params(problem, options),
    };
    if let Some(theta) = initial_theta {
        if theta.len() != layout.total {
            return Err(FitError::RowContext(format!(
                "resume theta has {} entries, layout has {}",
                theta.len(),
                layout.total
            )));
        }
        params.theta[layout.tone_c0] = theta[layout.tone_c0];
        for range in [
            layout.tone_beta.clone(),
            layout.tint_a.clone(),
            layout.tint_b.clone(),
            layout.g.clone(),
            layout.r.clone(),
            layout.lambda.clone(),
            layout.residual.clone(),
        ] {
            params.theta[range.clone()].copy_from_slice(&theta[range]);
        }
    }
    for index in 0..problem.images.len() {
        let range = layout.image(index);
        if let Some(nuisances) = initial_nuisances.and_then(|values| values.get(index)) {
            params.theta[range.start] = nuisances[0];
            params.theta[range.start + 1] = nuisances[1];
            params.theta[range.start + 2] = nuisances[2];
        } else {
            params.theta[range.start] = problem.images[index].exposure_hint.clamp(-8.0, 8.0);
            params.theta[range.start + 1] = 0.0;
            params.theta[range.start + 2] = 0.0;
        }
    }
    params.theta[layout.clip] = crate::layout::clip_coordinate(clip_k);
    seed_row_responses(problem, &mut params, rows);
    for (index, id) in problem.contributors.iter().enumerate() {
        if let Some((_, log_sigma)) = sigma.iter().find(|(candidate, _)| candidate == id) {
            params.theta[layout.sigma_of(index)] = *log_sigma;
        }
    }
    Ok(params)
}

const LOOK_ONLY: ActiveColumns = ActiveColumns {
    image: false,
    mode: false,
    wb: false,
    clip: false,
    response: false,
};

/// Where a feasibility pass charges its sample work.
enum FeasibilityBudget<'a> {
    /// The staged solve's remaining sample budget.
    Remaining(&'a mut f64),
    /// The converge driver's spent counter against the total sweep budget.
    Spent {
        spent: &'a mut SampleEvaluations,
        limit: f64,
    },
}

impl FeasibilityBudget<'_> {
    fn charge(&mut self, samples: usize) -> bool {
        match self {
            Self::Remaining(remaining) => {
                if **remaining < samples as f64 {
                    return false;
                }
                **remaining -= samples as f64;
                true
            }
            Self::Spent { spent, limit } => {
                if spent.get() as f64 + samples as f64 > *limit {
                    return false;
                }
                **spent += samples;
                true
            }
        }
    }
}

/// Whether `look` keeps every row of `images`/`rows` inside the evaluator domain.
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_rows_feasible(
    images: &[FitImage],
    rows: &[RowModel<'_>],
    clip_k: f64,
    look: &looklab_model::Look,
    options: &FitOptions,
    sigma: &[(ContributorId, f64)],
    row_exclusions: &[&[usize]],
    remaining: &mut f64,
    evaluations: &mut usize,
) -> Result<bool> {
    let mut problem = Problem::new_with_rows(images, rows, options)?;
    if row_exclusions.iter().any(|rows| !rows.is_empty()) {
        problem.retain_samples(options, |image, ordinal, _| {
            row_exclusions[image].binary_search(&ordinal).is_err()
        });
    }
    if !FeasibilityBudget::Remaining(remaining).charge(problem.samples.len()) {
        return Ok(false);
    }
    let params = seed_look_only_params(
        &problem,
        options,
        Some(look),
        clip_k,
        rows,
        None,
        None,
        sigma,
    )?;
    let mut blocks = vec![make_block(&problem, BlockKind::Tone, LOOK_ONLY)];
    let pass = problem.pass(
        &params,
        LOOK_ONLY,
        &mut blocks,
        false,
        false,
        false,
        IntentFilter::All,
    );
    *evaluations += 1;
    Ok(!pass.infeasible)
}

/// Whether a trial state keeps the native rows inside the evaluator domain.
fn trial_feasible(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
    budget: &mut FeasibilityBudget<'_>,
    evaluations: &mut usize,
) -> Result<bool> {
    let samples = problem.samples.len();
    if !budget.charge(samples) {
        return Ok(false);
    }
    let mut blocks = vec![make_block(problem, BlockKind::Tone, active)];
    let pass = problem.pass(
        params,
        active,
        &mut blocks,
        false,
        false,
        false,
        IntentFilter::NativeOnly,
    );
    *evaluations += 1;
    Ok(!pass.infeasible)
}

/// Zero unreachable residual coordinates only when the native rows stay feasible.
fn pin_residual_trial(
    problem: &Problem,
    params: &mut Params,
    mask: &ResidualMask,
    budget: &mut FeasibilityBudget<'_>,
    evaluations: &mut usize,
) -> Result<bool> {
    let before = params.clone();
    mask.pin(&mut params.theta[problem.layout.residual.clone()]);
    if trial_feasible(problem, params, LOOK_ONLY, budget, evaluations)? {
        Ok(true)
    } else {
        *params = before;
        Ok(false)
    }
}

/// Optimize only θ_L over rows that carry their own realization clip and control response.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_look_only_rows(
    images: &[FitImage],
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    clip_k: f64,
    rows: &[RowModel<'_>],
    previous: Option<&PreviousSupport>,
    initial_theta: Option<&[f64]>,
    initial_nuisances: Option<&[[f64; 3]]>,
    initial_lambdas: Option<StageLambdas>,
    initial_final_state: Option<FinalStageState>,
    free_nuisances: bool,
    sigma: &[(ContributorId, f64)],
    remaining: &mut f64,
    probes: ProbeRequest<'_>,
) -> Result<LookOnlyResult> {
    run_look_only_rows_with_capture_coordinates(
        images,
        options,
        initial,
        clip_k,
        rows,
        previous,
        initial_theta,
        initial_nuisances,
        initial_lambdas,
        initial_final_state,
        free_nuisances,
        None,
        sigma,
        remaining,
        probes,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_look_only_rows_with_capture_coordinates(
    images: &[FitImage],
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    clip_k: f64,
    rows: &[RowModel<'_>],
    previous: Option<&PreviousSupport>,
    initial_theta: Option<&[f64]>,
    initial_nuisances: Option<&[[f64; 3]]>,
    initial_lambdas: Option<StageLambdas>,
    initial_final_state: Option<FinalStageState>,
    free_nuisances: bool,
    capture_coordinates: Option<CaptureCoordinates>,
    sigma: &[(ContributorId, f64)],
    remaining: &mut f64,
    probes: ProbeRequest<'_>,
) -> Result<LookOnlyResult> {
    let owner = endpoint::open_from_env()?;
    let result = run_look_only_rows_impl(
        images,
        options,
        initial,
        clip_k,
        rows,
        previous,
        initial_theta,
        initial_nuisances,
        initial_lambdas,
        initial_final_state,
        free_nuisances,
        capture_coordinates,
        sigma,
        remaining,
        probes,
    );
    endpoint::finish(
        owner,
        result.is_ok(),
        if result.is_ok() {
            "conditional-complete"
        } else {
            "conditional-error"
        },
    )?;
    result
}

#[allow(clippy::too_many_arguments)]
fn run_look_only_rows_impl(
    images: &[FitImage],
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    clip_k: f64,
    rows: &[RowModel<'_>],
    previous: Option<&PreviousSupport>,
    initial_theta: Option<&[f64]>,
    initial_nuisances: Option<&[[f64; 3]]>,
    initial_lambdas: Option<StageLambdas>,
    initial_final_state: Option<FinalStageState>,
    free_nuisances: bool,
    capture_coordinates: Option<CaptureCoordinates>,
    sigma: &[(ContributorId, f64)],
    remaining: &mut f64,
    probes: ProbeRequest<'_>,
) -> Result<LookOnlyResult> {
    let problem = Problem::new_with_rows(images, rows, options)?;
    let problem = match capture_coordinates {
        Some(coordinates) => problem.with_capture_coordinates(coordinates),
        None => problem,
    };
    let layout = problem.layout.clone();
    let mut params = seed_look_only_params(
        &problem,
        options,
        initial,
        clip_k,
        rows,
        initial_theta,
        initial_nuisances,
        sigma,
    )?;
    if free_nuisances {
        seed_exposure_gauge(&problem, &mut params, true, false)?;
    }
    let active = ActiveColumns {
        image: free_nuisances,
        mode: false,
        wb: free_nuisances,
        clip: false,
        response: false,
    };
    let mut lambdas = initial_lambdas.unwrap_or(options.initial_lambdas);
    let warm = initial_theta.is_some() && initial_lambdas.is_some();
    let roles = prior_roles(&problem, &layout);
    let mut evaluations = 0usize;
    let mut terminal_mask: Option<ResidualMask> = None;
    let mut terminal_reason: &'static str = "sweeps";
    let mut terminal_stage = 0usize;
    let mut terminal_sweep = 0usize;
    let mut terminal_operator_rows = 0usize;
    let mut converge_state = ConvergeState {
        trust_radius: initial_final_state.and_then(|state| state.trust_radius),
        positive_trust_radius: initial_final_state.and_then(|state| state.positive_trust_radius),
        gradient_scale: initial_final_state.and_then(|state| state.gradient_reference),
        ..ConvergeState::default()
    };
    let look_stage = Stage {
        intents: IntentFilter::NativeOnly,
        blocks: STAGES[4].blocks,
        active,
        neutral: false,
        sweeps: 3,
        gcv: false,
        converge: true,
    };
    if fit_diag() {
        eprintln!(
            "lookfit start images {} samples {} budget_remaining {:.3e} theta {} sigma {} radius {} warm {}",
            problem.images.len(),
            problem.samples.len(),
            *remaining,
            params.theta.len(),
            problem.contributors.len(),
            converge_state
                .trust_radius
                .map_or(f64::NAN, |radius| radius.get()),
            warm
        );
    }
    let start_stage = if warm { 4 } else { 0 };
    for stage_index in start_stage..STAGES.len() {
        terminal_stage = stage_index;
        let stage = &STAGES[stage_index];
        if stage.converge {
            terminal_reason = "sweeps";
        }
        let kinds: Vec<BlockKind> = stage
            .blocks
            .iter()
            .copied()
            .filter(|kind| !is_response_kind(*kind))
            .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
            .collect();
        let mut blocks: Vec<BlockAcc> = look_only_blocks(&problem, &kinds, active);
        let penalties: Vec<Vec<f64>> = blocks
            .iter()
            .map(|block| block_penalty(&problem, block))
            .collect();
        let stage_sweeps = if stage.converge {
            options.max_sweeps.max(1)
        } else {
            stage.sweeps.min(options.max_sweeps.max(1))
        };
        if stage.converge {
            let mut sample_evaluations = SampleEvaluations::default();
            let used = (options.sweep_budget - *remaining).max(0.0);
            if used > 0.0 {
                sample_evaluations += used as usize;
            }
            let mut operator_rows = 0usize;
            for sweep_index in 0..stage_sweeps {
                terminal_sweep = sweep_index;
                let before = sample_evaluations.get();
                let outcome = converge_sweep(
                    &layout,
                    &problem,
                    &problem,
                    &look_stage,
                    options,
                    &mut params,
                    &mut blocks,
                    &penalties,
                    &lambdas,
                    &roles,
                    &mut evaluations,
                    &mut sample_evaluations,
                    problem.samples.len(),
                    stage_index,
                    sweep_index,
                    1e-3,
                    &mut operator_rows,
                    &mut converge_state,
                    SigmaPolicy::Frozen,
                    InfeasiblePolicy::Report,
                    "lookfit ",
                )?;
                let spent = sample_evaluations.get().saturating_sub(before);
                *remaining = (*remaining - spent as f64).max(0.0);
                match outcome {
                    ConvergeOutcome::Continue => {}
                    ConvergeOutcome::Stationary(report) | ConvergeOutcome::Converged(report) => {
                        converge_state.certificate = Some(report);
                        break;
                    }
                    ConvergeOutcome::Infeasible => {
                        terminal_reason = "stalled";
                        let samples = problem.samples.len();
                        if *remaining >= samples as f64 {
                            *remaining -= samples as f64;
                        }
                        let plain = problem.pass(
                            &params,
                            active,
                            &mut Vec::new(),
                            false,
                            false,
                            false,
                            IntentFilter::NativeOnly,
                        );
                        evaluations += 1;
                        if plain.infeasible {
                            return Err(FitError::EntryOutOfDomain);
                        }
                        break;
                    }
                    ConvergeOutcome::Budget => {
                        terminal_reason = "budget";
                        break;
                    }
                    ConvergeOutcome::Stalled => {
                        terminal_reason = "stalled";
                        break;
                    }
                    ConvergeOutcome::Unresolved(_) | ConvergeOutcome::PlateauUnresolved(_) => {
                        terminal_reason = "unresolved";
                        break;
                    }
                }
            }
            terminal_operator_rows = operator_rows;
            continue;
        }
        let mut damping: f64 = 1e-3;
        let mut previous: Option<(f64, Params)> = None;
        let mut gcv_done = false;
        let mut recent: Vec<f64> = Vec::new();
        let stage_sweeps = stage.sweeps.min(options.max_sweeps.max(1));
        // The stage entry was validated by the previous stage's kept step, or is the
        // seed whose typed error stands.
        let entry = params.clone();
        for _ in 0..stage_sweeps {
            let samples = problem.samples.len();
            if *remaining < samples as f64 {
                terminal_reason = "budget";
                break;
            }
            *remaining -= samples as f64;
            for block in &mut blocks {
                block.reset();
            }
            let pass = problem.pass(
                &params,
                active,
                &mut blocks,
                false,
                false,
                stage.neutral,
                IntentFilter::NativeOnly,
            );
            evaluations += 1;
            if pass.infeasible {
                // Every kept step is checked on all rows, so an infeasible entry state
                // can only be the seed or a bug.
                return Err(FitError::EntryOutOfDomain);
            }
            let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
            let cost =
                pass.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
            if let Some((previous_cost, previous_params)) = &previous
                && !accepted(*previous_cost, cost)
            {
                params = previous_params.clone();
                damping = (damping * 10.0).min(1e6);
                if damping >= 1e6 {
                    terminal_reason = "stalled";
                    break;
                }
                continue;
            }
            if previous
                .as_ref()
                .is_none_or(|(previous_cost, _)| cost < *previous_cost)
            {
                recent.push(cost);
                if recent.len() > 5 {
                    recent.remove(0);
                }
                if converged(&recent) {
                    break;
                }
            }
            previous = Some((cost, params.clone()));
            if stage.gcv && !gcv_done && options.run_gcv {
                choose_lambdas(
                    stage_index,
                    &problem,
                    &params,
                    &pass,
                    &blocks,
                    &penalties,
                    &mut lambdas,
                    options,
                )?;
                gcv_done = true;
                previous = Some((
                    pass.cost
                        + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options),
                    params.clone(),
                ));
            }

            let mut step = vec![0.0_f64; layout.total];
            solve_gauged_blocks(
                &problem,
                &roles,
                &params,
                options,
                &blocks,
                &penalties,
                &lambdas,
                damping,
                hessian_scale,
                StepLimit::WholeStep,
                &mut step,
            );
            let residual_mask = kinds
                .contains(&BlockKind::Residual)
                .then(|| ResidualMask::from_pass(&pass));
            if let Some(mask) = &residual_mask {
                let lambda = lam(&lambdas, BlockKind::Residual);
                let delta = residual_step(
                    &pass,
                    &params.theta[layout.residual.clone()],
                    lambda,
                    damping,
                    hessian_scale,
                    StepLimit::WholeStep,
                    mask,
                );
                for (index, value) in delta.iter().enumerate() {
                    step[layout.residual.start + index] = *value;
                }
            }
            apply_step(&mut params, &step);
            if let Some(mask) = &residual_mask {
                mask.pin(&mut params.theta[layout.residual.clone()]);
            }
            // Native rows constrain the step even when the current stage skips them.
            let feasible = trial_feasible(
                &problem,
                &params,
                active,
                &mut FeasibilityBudget::Remaining(remaining),
                &mut evaluations,
            )?;
            if !feasible {
                terminal_reason = "stalled";
                params = previous
                    .as_ref()
                    .map_or_else(|| entry.clone(), |(_, before)| before.clone());
                break;
            }
            damping = (damping * 0.3).max(1e-6);
        }
    }
    let certificate = certify_look(
        &problem,
        &mut params,
        options,
        &lambdas,
        active,
        converge_state.curvature.rows(problem.samples.len()),
        &mut evaluations,
        remaining,
        false,
        &mut terminal_mask,
    )?;
    // A state from a visit that did not certify is not a useful step scale for the next
    // row context; hand back `None` so the next visit initializes from its own gradient.
    let final_state =
        certificate
            .certificate
            .is_certified_stationary()
            .then_some(FinalStageState {
                trust_radius: converge_state.trust_radius,
                positive_trust_radius: converge_state.positive_trust_radius,
                gradient_reference: converge_state.gradient_scale,
            });
    let certified = certificate.certificate.is_certified_stationary();
    let terminal_stop = if certified {
        "stationary"
    } else {
        terminal_reason
    };
    let terminal_outcome = if certified {
        "certified-stationary"
    } else {
        match certificate.certificate {
            StationarityCertificate::CertifiedNonstationary { .. } => "nonconverged",
            StationarityCertificate::Unresolved { .. } => match terminal_reason {
                "budget" | "stalled" => terminal_reason,
                _ => "unresolved",
            },
            StationarityCertificate::CertifiedStationary { .. } => "certified-stationary",
        }
    };
    endpoint::record_terminal_params(
        terminal_outcome,
        terminal_stop,
        certified,
        terminal_stage,
        terminal_sweep,
        &params,
        &lambdas,
        terminal_mask.as_ref(),
        converge_state.trust_radius,
        converge_state.positive_trust_radius,
        converge_state.gradient_scale,
        terminal_operator_rows,
        &converge_state.recent,
        Some(&certificate),
    )?;
    tracing::info!(
        stage = "conditional-look",
        terminal_stage,
        terminal_sweep,
        stop = terminal_stop,
        outcome = terminal_outcome,
        evaluations,
        "converge stage finished"
    );
    if fit_diag() {
        print_look_certificate("final", &certificate);
        eprintln!(
            "lookfit end evaluations {} budget_remaining {:.3e} radius {} carried {}",
            evaluations,
            *remaining,
            converge_state
                .trust_radius
                .map_or(f64::NAN, |radius| radius.get()),
            final_state
                .and_then(|state| state.trust_radius)
                .map_or(f64::NAN, |radius| radius.get())
        );
    }
    let look = params.look();
    if problem.capture_coordinates.is_some() {
        problem.report_lightness(&params, &look)?;
    }
    let theta = params.theta.clone();
    let (probes, density) = match probes {
        ProbeRequest::Compute => {
            let (probes, density, _) =
                look_only_probes(&problem, &params, &lambdas, previous, options, None, None)?;
            (probes, density)
        }
        ProbeRequest::Defer(slot) => {
            let density = crate::density::build(&problem, &params, options.density_floor);
            *slot = Some(DeferredProbes {
                problem,
                params,
                lambdas,
            });
            (
                ProbeUncertainty {
                    exposure_origin_sd: None,
                    probes: Vec::new(),
                    ids: Vec::new(),
                    supported_fraction: 0.0,
                },
                density,
            )
        }
    };
    evaluations += 1;
    Ok(LookOnlyResult {
        look,
        probes,
        density,
        clip_k,
        evaluations,
        theta,
        lambdas,
        final_state,
        certificate: Some(certificate),
    })
}

/// Published probes and density at the supplied conditional state.
pub(crate) fn look_only_probes(
    problem: &Problem,
    params: &Params,
    lambdas: &StageLambdas,
    previous: Option<&PreviousSupport>,
    options: &FitOptions,
    origin_override: Option<Option<looklab_model::file::ExposureOriginSd>>,
    reference_space: Option<looklab_color::RgbSpace>,
) -> Result<(
    ProbeUncertainty,
    crate::types::Density,
    looklab_color::RgbSpace,
)> {
    let layout = problem.layout.clone();
    let look = params.look();
    let density = density::build(problem, params, options.density_floor);
    let frozen = ActiveColumns {
        image: false,
        mode: false,
        wb: false,
        clip: false,
        response: false,
    };
    let mask = options
        .fit_residual
        .then(|| uncertainty_residual_mask(problem, params, frozen).map(std::borrow::Cow::Owned))
        .transpose()?;
    let mut uncertainty_blocks = [make_joint_uncertainty_block(&layout, frozen, mask)];
    let uncertainty_pass =
        joint_uncertainty_pass(problem, params, frozen, &mut uncertainty_blocks)?;
    let penalty = joint_uncertainty_penalty(problem, lambdas, &uncertainty_blocks[0], false);
    let probes = uncertainty::probe_uncertainty(
        problem,
        params,
        &look,
        uncertainty::scalar_gauge_rows(problem, &uncertainty_blocks[0]),
        &mut uncertainty_blocks[0],
        &penalty,
        uncertainty_pass.active_samples.max(1) as f64 / uncertainty_pass.hessian_rows.max(1) as f64,
        lambdas,
        &uncertainty_pass.per_image_gradient,
        &density,
        options,
        previous,
        origin_override,
        reference_space,
    )?;
    let output_space = reference_space.unwrap_or_else(|| {
        problem
            .images
            .first()
            .map_or(looklab_color::RgbSpace::Srgb, |image| image.space)
    });
    Ok((probes, density, output_space))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_joint_probes(
    problem: &Problem,
    params: &Params,
    lambdas: &StageLambdas,
    moments: &[uncertainty::JointProbeMoment],
    previous: Option<&PreviousSupport>,
    options: &FitOptions,
    origin_override: Option<Option<looklab_model::file::ExposureOriginSd>>,
    reference_space: Option<looklab_color::RgbSpace>,
) -> Result<(
    ProbeUncertainty,
    crate::types::Density,
    looklab_color::RgbSpace,
)> {
    let density = density::build(problem, params, options.density_floor);
    let prior = double(combined_look_penalty(
        problem,
        &problem.layout,
        lambdas,
        problem.layout.residual.start,
        false,
    ));
    let space = reference_space.unwrap_or_else(|| {
        problem
            .images
            .first()
            .map_or(looklab_color::RgbSpace::Srgb, |image| image.space)
    });
    let probes = uncertainty::publish_joint_probes(
        problem,
        params,
        &params.look(),
        prior,
        lambdas,
        &density,
        moments,
        options,
        previous,
        origin_override,
        space,
    )?;
    Ok((probes, density, space))
}

fn pinned_residual_blocks(mask: &ResidualMask, theta: &[f64], fail_closed: bool) -> bool {
    fail_closed && mask.has_pinned_value(theta)
}

#[allow(clippy::too_many_arguments)]
fn certify_look(
    problem: &Problem,
    params: &mut Params,
    options: &FitOptions,
    lambdas: &StageLambdas,
    active: ActiveColumns,
    rows: HessianRows,
    evaluations: &mut usize,
    remaining: &mut f64,
    fail_closed_on_pin: bool,
    terminal_mask: &mut Option<ResidualMask>,
) -> Result<StationarityReport> {
    let report =
        |certificate: StationarityCertificate, work: Option<CertificateWork>| StationarityReport {
            origin: CertificateOrigin::PostFitRecertification,
            certificate,
            work,
            bounds: None,
        };
    let layout = problem.layout.clone();
    let roles = prior_roles(problem, &layout);
    let final_stage = STAGES.last().expect("stages");
    let kinds: Vec<BlockKind> = final_stage
        .blocks
        .iter()
        .copied()
        .filter(|kind| !is_response_kind(*kind))
        .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
        .collect();
    let mut blocks: Vec<BlockAcc> = look_only_blocks(problem, &kinds, active);
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(problem, block))
        .collect();
    let samples = problem.samples.len();
    let mut warm = None;
    for _ in 0..3 {
        if *remaining < samples as f64 {
            return Ok(report(
                StationarityCertificate::Unresolved {
                    termination: CertificateTermination::WorkLimit,
                },
                None,
            ));
        }
        *remaining -= samples as f64;
        for block in &mut blocks {
            block.reset();
        }
        let pass = problem.pass_with_rows(
            params,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            true,
            matches!(rows, HessianRows::All),
        );
        *evaluations += 1;
        if pass.infeasible || !pass.cost.is_finite() {
            return Ok(report(
                StationarityCertificate::Unresolved {
                    termination: CertificateTermination::InvalidObjective,
                },
                None,
            ));
        }
        let data_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        let mask = ResidualMask::from_pass(&pass);
        let residual_active = blocks.iter().any(|block| block.kind == BlockKind::Residual);
        if residual_active && mask.has_pinned_value(&params.theta[layout.residual.clone()]) {
            if pinned_residual_blocks(
                &mask,
                &params.theta[layout.residual.clone()],
                fail_closed_on_pin,
            ) {
                return Ok(report(
                    StationarityCertificate::Unresolved {
                        termination: CertificateTermination::PinViolation,
                    },
                    None,
                ));
            }
            if !pin_residual_trial(
                problem,
                params,
                &mask,
                &mut FeasibilityBudget::Remaining(remaining),
                evaluations,
            )? {
                return Ok(report(
                    StationarityCertificate::Unresolved {
                        termination: CertificateTermination::InvalidObjective,
                    },
                    None,
                ));
            }
            continue;
        }
        let certificate = stationarity_bound(
            &layout,
            problem,
            params,
            options,
            &blocks,
            &penalties,
            lambdas,
            &roles,
            &pass,
            data_scale,
            &mut warm,
            &mask,
            CertificateOrigin::PostFitRecertification,
        );
        *terminal_mask = endpoint::enabled().then(|| mask.into_owned());
        return Ok(certificate);
    }
    Ok(report(
        StationarityCertificate::Unresolved {
            termination: CertificateTermination::WorkLimit,
        },
        None,
    ))
}

pub(crate) struct ConditionedNuisances {
    pub images: Vec<ImageNuisances>,
    pub converged: bool,
    pub accepted: usize,
    pub attempts: usize,
    pub damping: f64,
    pub last_step: f64,
    pub gradient_max: f64,
}

/// Per-image exposure and WB offsets with the Look fixed, fitted on `images`.
pub(crate) fn condition_nuisances(
    images: &[FitImage],
    options: &FitOptions,
    look: &looklab_model::Look,
    model: Option<&ControlResponseModel>,
    clip_k: f64,
) -> Result<ConditionedNuisances> {
    condition_nuisances_with_sigma(images, options, look, model, clip_k, &[])
}

pub(crate) fn condition_nuisances_with_sigma(
    images: &[FitImage],
    options: &FitOptions,
    look: &looklab_model::Look,
    model: Option<&ControlResponseModel>,
    clip_k: f64,
    sigma: &[(ContributorId, f64)],
) -> Result<ConditionedNuisances> {
    condition_nuisances_inner(images, options, look, model, clip_k, sigma, None)
}

pub(crate) fn condition_nuisances_with_rows(
    images: &[FitImage],
    options: &FitOptions,
    look: &looklab_model::Look,
    clip_k: f64,
    sigma: &[(ContributorId, f64)],
    rows: &[RowModel<'_>],
) -> Result<ConditionedNuisances> {
    condition_nuisances_inner(images, options, look, None, clip_k, sigma, Some(rows))
}

/// Replaces each image block's curvature with the exact Hessian of the objective
/// in that image's three nuisance coordinates: the Student-t terms plus the
/// exact domain penalty, not the IRLS/Gauss-Newton approximation.
fn exact_nuisance_curvature(
    layout: &Layout,
    blocks: &[BlockAcc],
    pass: &PassOutput,
) -> Vec<Vec<f64>> {
    let total = layout.total;
    let mut direction = vec![0.0_f64; total];
    let mut product = vec![0.0_f64; total];
    let mut scratch = crate::predict::CurvatureScratch::default();
    let mut out = vec![Vec::new(); blocks.len()];
    for (block_index, block) in blocks.iter().enumerate() {
        let n = block.len();
        if n != 3 {
            continue;
        }
        let mut hessian = [0.0_f64; 9];
        let mut failed = false;
        let mut visit = |row: &HessianRow| {
            if !row
                .columns
                .iter()
                .any(|(column, _)| *column as usize == block.params[0])
            {
                return true;
            }
            let mut positions = [usize::MAX; 3];
            for (slot, global) in block.params.iter().enumerate() {
                if let Some(position) = row
                    .columns
                    .iter()
                    .position(|(column, _)| *column as usize == *global)
                {
                    positions[slot] = position;
                }
            }
            if positions.contains(&usize::MAX) {
                return true;
            }
            let derivatives = [
                row.columns[positions[0]].1,
                row.columns[positions[1]].1,
                row.columns[positions[2]].1,
            ];
            let terms = [
                row.robust_terms[positions[0]],
                row.robust_terms[positions[1]],
                row.robust_terms[positions[2]],
            ];
            for i in 0..3 {
                for j in 0..3 {
                    let dot = derivatives[i][0] * derivatives[j][0]
                        + derivatives[i][1] * derivatives[j][1]
                        + derivatives[i][2] * derivatives[j][2];
                    hessian[i * 3 + j] += row.weight * dot + row.robust * terms[i] * terms[j];
                }
            }
            let Some(curvature) = &row.curvature else {
                return true;
            };
            if curvature.prepare_scratch(&mut scratch).is_err() {
                failed = true;
                return false;
            }
            for i in 0..3 {
                for global in block.params.iter() {
                    direction[*global] = 0.0;
                    product[*global] = 0.0;
                }
                direction[block.params[i]] = 1.0;
                if curvature
                    .add_hvp(&direction, &mut product, &mut scratch)
                    .is_err()
                {
                    failed = true;
                    return false;
                }
                for j in 0..3 {
                    hessian[i * 3 + j] += product[block.params[j]];
                }
            }
            true
        };
        if let Some(source) = &pass.source {
            if source.visit_raw(block.image, &mut visit).is_err() {
                failed = true;
            }
        } else {
            for row in &pass.coupled_rows {
                if !visit(row) {
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        for i in 0..3 {
            for j in i + 1..3 {
                let value = 0.5 * (hessian[i * 3 + j] + hessian[j * 3 + i]);
                hessian[i * 3 + j] = value;
                hessian[j * 3 + i] = value;
            }
        }
        out[block_index] = hessian.to_vec();
    }
    out
}

fn rotate3(vectors: &[[f64; 3]; 3], direction: [f64; 3]) -> [f64; 3] {
    let mut out = [0.0_f64; 3];
    for (row, value) in out.iter_mut().enumerate() {
        for column in 0..3 {
            *value += vectors[row][column] * direction[column];
        }
    }
    out
}

fn jacobi_eigen_3(matrix: [[f64; 3]; 3]) -> ([f64; 3], [[f64; 3]; 3]) {
    let mut a = matrix;
    let mut vectors = [[1.0_f64, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..12 {
        for (p, q) in [(0usize, 1usize), (0, 2), (1, 2)] {
            let off = a[p][q];
            if off.abs() < 1e-18 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * off);
            let t = if theta >= 0.0 {
                1.0 / (theta + (1.0 + theta * theta).sqrt())
            } else {
                -1.0 / (-theta + (1.0 + theta * theta).sqrt())
            };
            let c = 1.0 / (1.0 + t * t).sqrt();
            let s = t * c;
            let app = a[p][p];
            let aqq = a[q][q];
            a[p][p] = c * c * app - 2.0 * s * c * off + s * s * aqq;
            a[q][q] = s * s * app + 2.0 * s * c * off + c * c * aqq;
            a[p][q] = 0.0;
            a[q][p] = 0.0;
            for k in 0..3 {
                if k != p && k != q {
                    let akp = a[k][p];
                    let akq = a[k][q];
                    a[k][p] = c * akp - s * akq;
                    a[p][k] = a[k][p];
                    a[k][q] = s * akp + c * akq;
                    a[q][k] = a[k][q];
                }
                let vkp = vectors[k][p];
                let vkq = vectors[k][q];
                vectors[k][p] = c * vkp - s * vkq;
                vectors[k][q] = s * vkp + c * vkq;
            }
        }
    }
    let mut values = [a[0][0], a[1][1], a[2][2]];
    for i in 0..3 {
        for j in i + 1..3 {
            if values[j] < values[i] {
                values.swap(i, j);
                for row in &mut vectors {
                    row.swap(i, j);
                }
            }
        }
    }
    (values, vectors)
}

/// Exact trust-region Newton step for a symmetric 3x3 model.
fn trust_region_step_3(
    hessian: [[f64; 3]; 3],
    gradient: [f64; 3],
    radius: f64,
) -> Option<([f64; 3], f64)> {
    let (values, vectors) = jacobi_eigen_3(hessian);
    let mut transformed = [0.0_f64; 3];
    for i in 0..3 {
        for j in 0..3 {
            transformed[i] += vectors[j][i] * gradient[j];
        }
    }
    let norm = |d: [f64; 3]| (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let predicted = |step: [f64; 3]| {
        let mut linear = 0.0;
        let mut quadratic = 0.0;
        for i in 0..3 {
            linear += gradient[i] * step[i];
            for j in 0..3 {
                quadratic += step[i] * hessian[i][j] * step[j];
            }
        }
        -linear - 0.5 * quadratic
    };
    if values[0] > 0.0 {
        let direction = [
            -transformed[0] / values[0],
            -transformed[1] / values[1],
            -transformed[2] / values[2],
        ];
        if norm(direction) <= radius {
            let step = rotate3(&vectors, direction);
            return Some((step, predicted(step)));
        }
    }
    let scale = transformed
        .iter()
        .fold(0.0_f64, |acc, value| acc.max(value.abs()));
    if values[0] < 0.0 && transformed[0].abs() <= 1e-12 * scale.max(1.0) {
        let mut direction = [0.0_f64; 3];
        for i in 1..3 {
            direction[i] = -transformed[i] / (values[i] - values[0]);
        }
        let squared = direction[1] * direction[1] + direction[2] * direction[2];
        if squared < radius * radius {
            direction[0] = (radius * radius - squared).sqrt();
            let step = rotate3(&vectors, direction);
            return Some((step, predicted(step)));
        }
    }
    let lower = (-values[0]).max(0.0);
    let mut low = lower + 1e-12 * (1.0 + lower);
    let gnorm = (transformed[0] * transformed[0]
        + transformed[1] * transformed[1]
        + transformed[2] * transformed[2])
        .sqrt();
    let mut high = (gnorm / radius - values[0]).max(low + 1.0);
    for _ in 0..64 {
        let middle = 0.5 * (low + high);
        let mut squared = 0.0;
        for i in 0..3 {
            let denominator = values[i] + middle;
            if denominator <= 0.0 {
                squared = f64::INFINITY;
                break;
            }
            let value = transformed[i] / denominator;
            squared += value * value;
        }
        if squared > radius * radius {
            low = middle;
        } else {
            high = middle;
        }
    }
    let shift = 0.5 * (low + high);
    let mut direction = [0.0_f64; 3];
    for i in 0..3 {
        direction[i] = -transformed[i] / (values[i] + shift);
    }
    if direction.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let step = rotate3(&vectors, direction);
    Some((step, predicted(step)))
}

fn adapt_radius(radius: f64, realized: f64, predicted: f64, at_boundary: bool) -> f64 {
    let ratio = if predicted > 1e-12 {
        realized / predicted
    } else {
        0.0
    };
    if ratio < 0.25 {
        (radius * 0.25).max(1e-6)
    } else if ratio > 0.75 && at_boundary {
        (radius * 2.0).min(1e3)
    } else {
        radius
    }
}

fn nuisance_prior_cost(
    problem: &Problem,
    params: &Params,
    image: usize,
    options: &FitOptions,
) -> f64 {
    let range = params.layout.image(image);
    let exposure = params.theta[range.start] - problem.images[image].exposure_hint;
    let wb_r = params.theta[range.start + 1];
    let wb_b = params.theta[range.start + 2];
    0.5 * (exposure * exposure / (options.exposure_prior_sd * options.exposure_prior_sd)
        + (wb_r * wb_r + wb_b * wb_b)
            / (options.capture_wb_prior_sd.0 * options.capture_wb_prior_sd.0))
}

fn condition_nuisances_inner(
    images: &[FitImage],
    options: &FitOptions,
    look: &looklab_model::Look,
    model: Option<&ControlResponseModel>,
    clip_k: f64,
    sigma: &[(ContributorId, f64)],
    rows: Option<&[RowModel<'_>]>,
) -> Result<ConditionedNuisances> {
    let problem = match rows {
        Some(rows) => Problem::new_with_rows(images, rows, options)?,
        None => Problem::new_with(images, model, options)?,
    };
    let layout = problem.layout.clone();
    let mut params = params_from_look(&problem, look);
    if let Some(rows) = rows {
        seed_row_responses(&problem, &mut params, rows);
    } else if let Some(model) = model {
        seed_response_params(&problem, &mut params, model);
        seed_mode_params(&problem, &mut params, model);
    }
    for index in 0..problem.images.len() {
        let range = layout.image(index);
        params.theta[range.start] = problem.images[index].exposure_hint.clamp(-8.0, 8.0);
        params.theta[range.start + 1] = 0.0;
        params.theta[range.start + 2] = 0.0;
    }
    params.theta[layout.clip] = crate::layout::clip_coordinate(clip_k);
    for (index, id) in problem.contributors.iter().enumerate() {
        if let Some((_, log_sigma)) = sigma.iter().find(|(candidate, _)| candidate == id) {
            params.theta[layout.sigma_of(index)] = *log_sigma;
        }
    }
    let active = ActiveColumns {
        image: true,
        mode: false,
        wb: true,
        clip: false,
        response: false,
    };
    let mut blocks: Vec<BlockAcc> = (0..problem.images.len())
        .map(|index| make_image_block_with_banks(&layout, index, active, HessianBanks::Step))
        .collect();
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(&problem, block))
        .collect();
    let roles = prior_roles(&problem, &layout);
    let lambdas = options.initial_lambdas;
    let mut damping: f64 = 1e-3;
    let mut recent: Vec<f64> = Vec::new();
    let mut accepted_count = 0usize;
    let mut attempts = 0usize;
    let mut last_step = 0.0_f64;
    let max_attempts = options.max_sweeps.clamp(1, 8).max(5) * 3;
    for block in &mut blocks {
        block.reset();
    }
    let use_analytic = problem.samples.len() <= FULL_ROW_LIMIT;
    let mut pass = if use_analytic {
        problem.pass_with_analytic_rows(
            &params,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
            HessianRows::All,
        )
    } else {
        problem.pass(
            &params,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
        )
    };
    let mut exact = if use_analytic && !pass.infeasible {
        let exact = exact_nuisance_curvature(&layout, &blocks, &pass);
        pass.source = None;
        exact
    } else {
        Vec::new()
    };
    if pass.infeasible {
        for block in &mut blocks {
            block.reset();
        }
        pass = problem.pass(
            &params,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
        );
        exact.clear();
    }
    let mut radii = vec![STEP_RADIUS; problem.images.len()];
    let mut predicted = vec![0.0_f64; problem.images.len()];
    let mut at_boundary = vec![false; problem.images.len()];
    let mut cost =
        pass.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
    recent.push(cost);
    let mut last_gradient = gradient_max(GradientArgs {
        layout: &layout,
        problem: &problem,
        params: &params,
        options,
        blocks: &blocks,
        penalties: &penalties,
        lambdas: &lambdas,
        roles: &roles,
    });
    let mut converged_fit =
        !pass.infeasible && cost.is_finite() && last_gradient <= STATIONARY_GRADIENT;
    for _ in 0..max_attempts {
        if converged_fit {
            break;
        }
        attempts += 1;
        if fit_diag() {
            eprintln!(
                "nuisance attempt {attempts} start cost {cost:.12e} damping {damping:.3e} history {}",
                recent.len()
            );
        }
        if !exact.is_empty() {
            for (block, matrix) in blocks.iter_mut().zip(exact.iter()) {
                let n = block.len();
                if matrix.len() == n * n {
                    block.hessian.clone_from(matrix);
                    for i in 0..n {
                        block.full_diagonal[i] = matrix[i * n + i].abs().max(1.0);
                    }
                }
            }
        }
        let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        predicted.fill(0.0);
        at_boundary.fill(false);
        let mut step = vec![0.0_f64; layout.total];
        let mut failed = false;
        for (index, block) in blocks.iter().enumerate() {
            let block_scale = if exact.get(index).is_some_and(|matrix| !matrix.is_empty()) {
                1.0
            } else {
                hessian_scale
            };
            let n = block.len();
            let (prior_gradient, prior_curvature) =
                prior_terms(&problem, &roles, &params, options, block);
            let lambda = block_lambda(block, &lambdas);
            let identity = identity_curvature(&layout, block);
            let identity_slope = identity_gradient(&layout, block, &params.theta);
            let mut hessian = [[0.0_f64; 3]; 3];
            let mut gradient = [0.0_f64; 3];
            for i in 0..n {
                gradient[i] = block.gradient[i] + prior_gradient[i] + identity_slope[i];
                let mut smooth = 0.0;
                for j in 0..n {
                    hessian[i][j] = block_scale * block.hessian[i * n + j]
                        + lambda * penalties[index][i * n + j];
                    smooth += penalties[index][i * n + j] * params.theta[block.params[j]];
                }
                hessian[i][i] += prior_curvature[i] + identity[i];
                gradient[i] += lambda * smooth;
            }
            match trust_region_step_3(hessian, gradient, radii[index]) {
                Some((direction, reduction)) => {
                    for i in 0..n {
                        step[block.params[i]] = direction[i];
                    }
                    let norm = (direction[0] * direction[0]
                        + direction[1] * direction[1]
                        + direction[2] * direction[2])
                        .sqrt();
                    at_boundary[index] = norm >= 0.99 * radii[index];
                    predicted[index] = reduction;
                }
                None => {
                    let outcome = solve_block(
                        &layout,
                        block,
                        &mut step,
                        &penalties[index],
                        &prior_gradient,
                        &prior_curvature,
                        &params,
                        &lambdas,
                        damping,
                        block_scale,
                        StepLimit::WholeStep,
                    );
                    match outcome {
                        BlockStep::Solved(reduction) => predicted[index] = reduction,
                        BlockStep::Failed => failed = true,
                    }
                }
            }
        }
        if failed {
            damping = (damping * 10.0).min(1e6);
            if fit_diag() {
                eprintln!(
                    "nuisance attempt {attempts} trust-region step failed damping {damping:.3e}"
                );
            }
            if damping >= 1e6 {
                break;
            }
            continue;
        }
        let mut trial = params.clone();
        apply_step(&mut trial, &step);
        last_step = step.iter().fold(0.0_f64, |acc, value| {
            if value.is_finite() {
                acc.max(value.abs())
            } else {
                f64::INFINITY
            }
        });
        for block in &mut blocks {
            block.reset();
        }
        let trial_pass = problem.pass(
            &trial,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
        );
        let trial_cost =
            trial_pass.cost + total_cost(&problem, &trial, &blocks, &penalties, &lambdas, options);
        for index in 0..problem.images.len() {
            let base =
                pass.image_cost[index] + nuisance_prior_cost(&problem, &params, index, options);
            let trial_image = trial_pass.image_cost[index]
                + nuisance_prior_cost(&problem, &trial, index, options);
            let realized = base - trial_image;
            radii[index] =
                adapt_radius(radii[index], realized, predicted[index], at_boundary[index]);
        }
        if accepted(cost, trial_cost) {
            accepted_count += 1;
            params = trial;
            if use_analytic {
                for block in &mut blocks {
                    block.reset();
                }
                let mut analytic = problem.pass_with_analytic_rows(
                    &params,
                    active,
                    &mut blocks,
                    false,
                    false,
                    false,
                    IntentFilter::All,
                    HessianRows::All,
                );
                if analytic.infeasible {
                    if fit_diag() {
                        eprintln!(
                            "nuisance attempt {attempts} analytic curvature unavailable at the accepted state"
                        );
                    }
                    exact.clear();
                    for block in &mut blocks {
                        block.reset();
                    }
                    pass = problem.pass(
                        &params,
                        active,
                        &mut blocks,
                        false,
                        false,
                        false,
                        IntentFilter::All,
                    );
                    cost = pass.cost
                        + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
                } else {
                    exact = exact_nuisance_curvature(&layout, &blocks, &analytic);
                    analytic.source = None;
                    pass = analytic;
                    cost = pass.cost
                        + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
                }
            } else {
                exact.clear();
                for block in &mut blocks {
                    block.reset();
                }
                pass = problem.pass(
                    &params,
                    active,
                    &mut blocks,
                    false,
                    false,
                    false,
                    IntentFilter::All,
                );
                cost = pass.cost
                    + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
            }
            let gradient = gradient_max(GradientArgs {
                layout: &layout,
                problem: &problem,
                params: &params,
                options,
                blocks: &blocks,
                penalties: &penalties,
                lambdas: &lambdas,
                roles: &roles,
            });
            let accepted_damping = damping;
            damping = (damping * 0.3).max(1e-6);
            recent.push(cost);
            if recent.len() > 5 {
                recent.remove(0);
            }
            let stationary = gradient <= STATIONARY_GRADIENT;
            last_gradient = gradient;
            let stable_step = accepted_damping <= 1e-2 && last_step <= 1e-6 && stationary;
            let stable_cost = accepted_damping <= 1e-2 && stationary && recent.len() >= 3 && {
                let last = recent[recent.len() - 1];
                let previous = recent[recent.len() - 2];
                (last - previous).abs() <= 1e-4 * last.abs().max(1.0)
            };
            if fit_diag() {
                eprintln!(
                    "nuisance attempt {attempts} accepted cost {cost:.12e} gradient {gradient:.9e} damping {accepted_damping:.3e} step {last_step:.9e} history {}",
                    recent.len()
                );
                print_block_gradients(
                    "nuisance", &layout, &problem, &params, options, &blocks, &penalties, &lambdas,
                    &roles,
                );
            }
            if gradient <= 1e-5
                || stable_step
                || stable_cost
                || (accepted_damping <= 1e-2 && stationary && converged(&recent))
            {
                converged_fit = true;
                break;
            }
        } else {
            damping = (damping * 10.0).min(1e6);
            if damping >= 1e6 {
                if fit_diag() {
                    eprintln!(
                        "nuisance attempt {attempts} rejected damping cap cost {cost:.12e} history {}",
                        recent.len()
                    );
                }
                break;
            }
            for block in &mut blocks {
                block.reset();
            }
            pass = problem.pass(
                &params,
                active,
                &mut blocks,
                false,
                false,
                false,
                IntentFilter::All,
            );
            cost =
                pass.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
            recent.push(cost);
            if recent.len() > 5 {
                recent.remove(0);
            }
            let gradient = gradient_max(GradientArgs {
                layout: &layout,
                problem: &problem,
                params: &params,
                options,
                blocks: &blocks,
                penalties: &penalties,
                lambdas: &lambdas,
                roles: &roles,
            });
            last_gradient = gradient;
            if fit_diag() {
                eprintln!(
                    "nuisance attempt {attempts} rejected cost {cost:.12e} gradient {gradient:.9e} damping {damping:.3e} step {last_step:.9e} history {}",
                    recent.len()
                );
                print_block_gradients(
                    "nuisance", &layout, &problem, &params, options, &blocks, &penalties, &lambdas,
                    &roles,
                );
            }
            if gradient <= 1e-5 || (gradient <= STATIONARY_GRADIENT && converged(&recent)) {
                converged_fit = true;
                break;
            }
        }
    }
    let mut out = Vec::with_capacity(problem.images.len());
    for index in 0..problem.images.len() {
        let nuisance = params.image(index);
        out.push(ImageNuisances {
            exposure: nuisance[0],
            wb_log_r: nuisance[1],
            wb_log_b: nuisance[2],
            exposure_mode: images[index].exposure_mode,
            contributor: images[index].contributor,
            weight: problem.images[index].trust,
        });
    }
    if fit_diag() {
        eprintln!(
            "nuisance done converged {converged_fit} accepted {accepted_count} attempts {attempts} damping {damping:.3e} step {last_step:.9e} gradient {last_gradient:.9e}"
        );
    }
    Ok(ConditionedNuisances {
        images: out,
        converged: converged_fit,
        accepted: accepted_count,
        attempts,
        damping,
        last_step,
        gradient_max: last_gradient,
    })
}

/// Fit without the probe/response uncertainty.
pub(crate) fn run_quick(
    images: &[FitImage],
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    model: Option<&ControlResponseModel>,
) -> Result<FitResult> {
    run_quick_impl(images, options, initial, model, None)
}

#[derive(Default)]
pub(crate) struct FoldWorkspace {
    banks: Vec<Vec<f64>>,
}

impl FoldWorkspace {
    pub(crate) fn run_quick(
        &mut self,
        images: &[FitImage],
        options: &FitOptions,
        model: Option<&ControlResponseModel>,
    ) -> Result<FitResult> {
        run_quick_impl(images, options, None, model, Some(self))
    }

    fn recycle(&mut self, blocks: Vec<BlockAcc>) {
        self.banks.extend(
            blocks
                .into_iter()
                .flat_map(|block| [block.hessian, block.gn_hessian, block.spd_hessian])
                .filter(|bank| !bank.is_empty()),
        );
    }
}

fn run_quick_impl(
    images: &[FitImage],
    options: &FitOptions,
    initial: Option<&looklab_model::Look>,
    model: Option<&ControlResponseModel>,
    workspace: Option<&mut FoldWorkspace>,
) -> Result<FitResult> {
    run_inner(
        images,
        options,
        model.cloned(),
        Vec::new(),
        initial,
        false,
        None,
        None,
        FitMode::Main,
        workspace,
    )
    .map(|(result, _)| result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    Main,
    Reference,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepLimit {
    WholeStep,
    PerBlock,
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
    excluded: Vec<ExcludedImage>,
    initial: Option<&looklab_model::Look>,
    want_uncertainty: bool,
    previous: Option<&PreviousSupport>,
    resume: Option<&FitState>,
    mode: FitMode,
    workspace: Option<&mut FoldWorkspace>,
) -> Result<(FitResult, Option<FitState>)> {
    let owner = endpoint::open_from_env()?;
    let result = run_inner_impl(
        images,
        options,
        model,
        excluded,
        initial,
        want_uncertainty,
        previous,
        resume,
        mode,
        workspace,
    );
    endpoint::finish(
        owner,
        result.is_ok(),
        if result.is_ok() {
            "fit-complete"
        } else {
            "fit-error"
        },
    )?;
    result
}

#[allow(clippy::too_many_arguments)]
fn run_inner_impl(
    images: &[FitImage],
    options: &FitOptions,
    model: Option<ControlResponseModel>,
    excluded: Vec<ExcludedImage>,
    initial: Option<&looklab_model::Look>,
    want_uncertainty: bool,
    previous: Option<&PreviousSupport>,
    resume: Option<&FitState>,
    mode: FitMode,
    mut workspace: Option<&mut FoldWorkspace>,
) -> Result<(FitResult, Option<FitState>)> {
    let reference_mode = mode == FitMode::Reference;
    let mut native_positions: Vec<Option<usize>> = vec![None; images.len()];
    let mut native = Vec::new();
    for (index, image) in images.iter().enumerate() {
        if image.intent == ImageIntent::Native {
            native_positions[index] = Some(native.len());
            native.push(image.clone());
        }
    }
    if native.is_empty() {
        return Err(crate::types::FitError::NoNativeImages);
    }
    let problem = Problem::new_with(&native, model.as_ref(), options)?;
    if fit_diag() {
        eprintln!(
            "fit start reference {reference_mode} resume {} images {} samples {} hessian {} max_sweeps {} budget {:.3e}",
            resume.is_some(),
            problem.images.len(),
            problem.samples.len(),
            problem.hessian.len(),
            options.max_sweeps,
            options.sweep_budget
        );
    }
    // Warm-up subsampling only saves time on large pools; small many-image pools pay
    // little for the full set and start the final stage from a converged point.
    let subsample_warmup = model.is_some()
        || problem.images.len() < 24
        || problem.samples.len() as f64 > options.sweep_budget / 64.0;
    let early_problem = if subsample_warmup
        && options.early_samples_per_image > 0
        && options.early_samples_per_image < options.max_samples_per_image
    {
        let early = subsample_images(&native, options.early_samples_per_image);
        Some(Problem::new_with(&early, model.as_ref(), options)?.with_cache_budget_of(&problem))
    } else {
        None
    };
    let layout = problem.layout.clone();
    let (mut params, residual_mask) = standalone_reference(&problem, options)?;
    let roles = prior_roles(&problem, &layout);
    let mut lambdas = options.initial_lambdas;
    let mut evaluations = 1usize;
    let mut sample_evaluations = SampleEvaluations::default();
    sample_evaluations += problem.samples.len();
    if let Some(state) = resume.filter(|state| state.generation != FitStateGeneration::CURRENT)
        && fit_diag()
    {
        eprintln!(
            "fit resume generation {} current {}",
            state.generation.0,
            FitStateGeneration::CURRENT.0
        );
    }
    let resume = current_resume(resume);
    let resume = match resume {
        Some(state) if state.theta.len() != params.theta.len() => {
            if fit_diag() {
                eprintln!(
                    "fit resume rejected layout {} current {}",
                    state.theta.len(),
                    params.theta.len()
                );
            }
            None
        }
        Some(state) if state.residual_mask != residual_mask.free() => {
            if fit_diag() {
                eprintln!("fit resume rejected residual coordinate frame");
            }
            None
        }
        other => other,
    };
    let resume = resume.filter(|state| {
        let mut guess = params.clone();
        guess.theta.copy_from_slice(&state.theta);
        if accept_standalone_guess(
            &problem,
            &residual_mask,
            &mut params,
            guess,
            &mut evaluations,
            &mut sample_evaluations,
            "resume",
        ) {
            lambdas = state.lambdas;
            true
        } else {
            false
        }
    });
    if resume.is_none()
        && let Some(look) = initial
    {
        let mut guess = params.clone();
        apply_look(&problem, &mut guess, &look.with_owned_neutral_axis());
        residual_mask.pin(&mut guess.theta[layout.residual.clone()]);
        accept_standalone_guess(
            &problem,
            &residual_mask,
            &mut params,
            guess,
            &mut evaluations,
            &mut sample_evaluations,
            "warm look",
        );
    }
    if !reference_mode && model.is_some() && resume.is_none() {
        let reference: Vec<FitImage> = native
            .iter()
            .enumerate()
            .filter(|(index, _)| problem.terms[*index].is_empty())
            .map(|(_, image)| image.clone())
            .collect();
        if reference.len() >= 4 && reference.len() < native.len() {
            let reference_fit = run_reference(&reference, options, model.as_ref())?;
            evaluations += reference_fit.diagnostics.evaluations;
            sample_evaluations += reference_fit.diagnostics.sample_evaluations;
            let mut guess = params.clone();
            apply_look(&problem, &mut guess, &reference_fit.look);
            residual_mask.pin(&mut guess.theta[layout.residual.clone()]);
            accept_standalone_guess(
                &problem,
                &residual_mask,
                &mut params,
                guess,
                &mut evaluations,
                &mut sample_evaluations,
                "reference look",
            );
        }
        if !problem.layout.response.is_empty() {
            let mut guess = params.clone();
            let mut guess_lambdas = lambdas;
            let before = evaluations;
            run_frozen_responses(
                &problem,
                &mut guess,
                options,
                &mut guess_lambdas,
                &mut evaluations,
                IntentFilter::NativeOnly,
            )?;
            sample_evaluations += (evaluations - before) * problem.samples.len();
            if seed_exposure_gauge(&problem, &mut guess, true, true).is_err() {
                tracing::info!(
                    guess = "frozen response",
                    used = false,
                    "standalone initialization"
                );
            } else if accept_standalone_guess(
                &problem,
                &residual_mask,
                &mut params,
                guess,
                &mut evaluations,
                &mut sample_evaluations,
                "frozen response",
            ) {
                lambdas = guess_lambdas;
            }
        }
    }

    let warmup_allowed =
        (options.sweep_budget / problem.samples.len().max(1) as f64).clamp(8.0, 64.0) as usize;
    let mut final_converged = false;
    let mut certificate: Option<StationarityReport> = None;
    let mut operator_rows = 0usize;
    let mut terminal_reason: &'static str = "sweeps";
    let mut terminal_sweep = 0usize;
    let mut terminal_gradient_scale: Option<f64> = None;
    let mut final_curvature = RefinementCurvature::default();
    let mut resume_state: Option<FitState> = None;
    let mut cert_warm: Option<Vec<f64>> = None;
    let mut recent: Vec<f64> = Vec::new();
    let mut trust_radius = resume.and_then(|state| state.trust_radius);
    let mut positive_trust_radius = resume.and_then(|state| state.positive_trust_radius);
    let start_stage = resume.map_or(0, |state| state.stage.min(STAGES.len()));
    let mut terminal_stage = start_stage.min(STAGES.len() - 1);
    for (stage_index, stage) in STAGES.iter().enumerate() {
        if stage_index < start_stage {
            continue;
        }
        terminal_stage = stage_index;
        let stage_sweeps = if stage.converge {
            options.max_sweeps.max(1)
        } else {
            stage
                .sweeps
                .min(options.max_sweeps.max(1))
                .min(warmup_allowed)
        };
        let stage_problem = if stage.converge {
            &problem
        } else {
            early_problem.as_ref().unwrap_or(&problem)
        };
        let (kinds, mut blocks, penalties) = stage_blocks_with_workspace(
            stage,
            stage_problem,
            options,
            stage_banks(stage, options),
            if stage.converge {
                workspace.as_deref_mut()
            } else {
                None
            },
        );
        let resuming = resume.is_some_and(|state| state.stage == stage_index);
        let start_sweep = if resuming {
            resume.map_or(0, |state| state.sweep).min(stage_sweeps)
        } else {
            0
        };
        let mut damping: f64 = if resuming {
            resume.map_or(1e-3, |state| state.damping)
        } else {
            1e-3
        };
        let mut last_cost: Option<f64> = None;
        let mut gcv_done = false;
        let mut accepted_state = false;
        let gradient_scale: Option<f64> = None;
        recent.clear();
        if resuming && let Some(state) = resume {
            let objective = plateau_objective(&problem, &params, &lambdas, stage_index, options);
            accepted_state = state.plateau.compatible(&objective) && state.plateau.pending;
            recent = resume_history(state, &objective);
            if state.plateau.compatible(&objective) {
                final_curvature = state.plateau.curvature;
            }
        }
        if fit_diag() && resuming {
            eprintln!(
                "fit resume stage {stage_index} start_sweep {start_sweep} of {stage_sweeps} empty {} damping {damping:.3e}",
                start_sweep >= stage_sweeps
            );
        }
        let mut converge_state: Option<ConvergeState> = None;
        for sweep_index in start_sweep..stage_sweeps {
            terminal_sweep = sweep_index;
            if stage.converge {
                let state = converge_state.get_or_insert_with(|| ConvergeState {
                    recent: recent.clone(),
                    accepted_state,
                    certificate,
                    curvature: final_curvature,
                    trust_radius,
                    positive_trust_radius,
                    gradient_scale,
                    cert_warm: cert_warm.clone(),
                    ..ConvergeState::default()
                });
                let outcome = converge_sweep(
                    &layout,
                    &problem,
                    stage_problem,
                    stage,
                    options,
                    &mut params,
                    &mut blocks,
                    &penalties,
                    &lambdas,
                    &roles,
                    &mut evaluations,
                    &mut sample_evaluations,
                    stage_problem.samples.len(),
                    stage_index,
                    sweep_index,
                    damping,
                    &mut operator_rows,
                    state,
                    SigmaPolicy::Live,
                    InfeasiblePolicy::Standalone(&residual_mask),
                    "",
                )?;
                match outcome {
                    ConvergeOutcome::Continue => continue,
                    ConvergeOutcome::Stationary(report) => {
                        state.certificate = Some(report);
                        state.accepted_state = true;
                        continue;
                    }
                    ConvergeOutcome::Converged(report) => {
                        state.certificate = Some(report);
                        final_converged = true;
                        break;
                    }
                    ConvergeOutcome::Infeasible => {
                        unreachable!("the standalone policy reports a stalled infeasible pass")
                    }
                    ConvergeOutcome::Budget => {
                        terminal_reason = "budget";
                        if fit_diag() {
                            eprintln!(
                                "fit checkpoint stage {stage_index} sweep {sweep_index} reason budget damping {damping:.3e}"
                            );
                        }
                        resume_state = Some(checkpoint_state(
                            &problem,
                            &params,
                            lambdas,
                            stage_index,
                            sweep_index,
                            damping,
                            options,
                            &residual_mask,
                            &state.recent,
                            state.accepted_state,
                        ));
                        break;
                    }
                    ConvergeOutcome::PlateauUnresolved(report) => {
                        terminal_reason = "unresolved";
                        state.certificate = Some(report);
                        break;
                    }
                    ConvergeOutcome::Unresolved(report) => {
                        terminal_reason = "unresolved";
                        state.certificate = Some(report);
                        if fit_diag() {
                            eprintln!(
                                "fit checkpoint stage {stage_index} sweep {sweep_index} reason certificate damping {damping:.3e} history {}",
                                state.recent.len()
                            );
                        }
                        resume_state = Some(checkpoint_state(
                            &problem,
                            &params,
                            lambdas,
                            stage_index,
                            sweep_index,
                            damping,
                            options,
                            &residual_mask,
                            &state.recent,
                            state.accepted_state,
                        ));
                        break;
                    }
                    ConvergeOutcome::Stalled => {
                        terminal_reason = "stalled";
                        if fit_diag() {
                            eprintln!(
                                "fit checkpoint stage {stage_index} sweep {sweep_index} reason joint damping {damping:.3e} history {}",
                                state.recent.len()
                            );
                        }
                        resume_state = Some(checkpoint_state(
                            &problem,
                            &params,
                            lambdas,
                            stage_index,
                            sweep_index,
                            damping,
                            options,
                            &residual_mask,
                            &state.recent,
                            state.accepted_state,
                        ));
                        break;
                    }
                }
            }
            let samples_per_pass = stage_problem.samples.len();
            let check_full = stage.neutral || !core::ptr::eq(stage_problem, &problem);
            let feasibility_samples = if check_full { problem.samples.len() } else { 0 };
            if sample_evaluations.get() as f64 + (2 * samples_per_pass + feasibility_samples) as f64
                > options.sweep_budget
            {
                terminal_reason = "budget";
                if fit_diag() {
                    eprintln!(
                        "fit checkpoint stage {stage_index} sweep {sweep_index} reason budget damping {damping:.3e}"
                    );
                }
                resume_state = Some(checkpoint_state(
                    &problem,
                    &params,
                    lambdas,
                    stage_index,
                    sweep_index,
                    damping,
                    options,
                    &residual_mask,
                    &recent,
                    accepted_state,
                ));
                break;
            }
            sample_evaluations += samples_per_pass;
            for block in &mut blocks {
                block.reset();
            }
            let pass = stage_problem.pass(
                &params,
                stage.active,
                &mut blocks,
                false,
                false,
                stage.neutral,
                IntentFilter::NativeOnly,
            );
            evaluations += 1;
            let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
            let mut cost =
                pass.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
            if last_cost.is_none_or(|previous| cost < previous) {
                recent.push(cost);
                if recent.len() > 5 {
                    recent.remove(0);
                }
            } else {
                recent.clear();
            }
            last_cost = Some(cost);

            if stage.gcv && !gcv_done && options.run_gcv {
                choose_lambdas(
                    stage_index,
                    &problem,
                    &params,
                    &pass,
                    &blocks,
                    &penalties,
                    &mut lambdas,
                    options,
                )?;
                gcv_done = true;
                cost = pass.cost
                    + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
                last_cost = Some(cost);
                recent.clear();
                certificate = None;
            }

            if converged(&recent) {
                break;
            }

            let step_params = params.clone();
            let mut step = vec![0.0_f64; layout.total];
            solve_gauged_blocks(
                &problem,
                &roles,
                &params,
                options,
                &blocks,
                &penalties,
                &lambdas,
                damping,
                hessian_scale,
                StepLimit::PerBlock,
                &mut step,
            );
            let step_mask = kinds
                .contains(&BlockKind::Residual)
                .then_some(&residual_mask);
            if let Some(mask) = step_mask {
                let delta = residual_step(
                    &pass,
                    &params.theta[layout.residual.clone()],
                    lam(&lambdas, BlockKind::Residual),
                    damping,
                    hessian_scale,
                    StepLimit::PerBlock,
                    mask,
                );
                for (index, value) in delta.iter().enumerate() {
                    step[layout.residual.start + index] = *value;
                }
            }
            apply_step(&mut params, &step);
            if let Some(mask) = step_mask {
                mask.pin(&mut params.theta[layout.residual.clone()]);
            }
            let trial = stage_problem.pass(
                &params,
                stage.active,
                &mut [],
                false,
                false,
                stage.neutral,
                IntentFilter::NativeOnly,
            );
            evaluations += 1;
            sample_evaluations += samples_per_pass;
            let trial_cost =
                trial.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, options);
            let mut feasible = !trial.infeasible && accepted(cost, trial_cost);
            if feasible && check_full {
                let full = problem.pass(
                    &params,
                    ActiveColumns::ALL,
                    &mut [],
                    false,
                    false,
                    false,
                    IntentFilter::NativeOnly,
                );
                evaluations += 1;
                sample_evaluations += feasibility_samples;
                feasible = !full.infeasible && full.cost.is_finite();
                if !feasible && fit_diag() {
                    eprintln!(
                        "fit stage {stage_index} sweep {sweep_index} rejected full-domain trial"
                    );
                }
            }
            if !feasible {
                params = step_params;
                damping = (damping * 10.0).min(1e6_f64);
                if fit_diag() {
                    eprintln!(
                        "fit stage {stage_index} sweep {sweep_index} rejected trial {trial_cost:.12e} current {cost:.12e} damping {damping:.3e} history {}",
                        recent.len()
                    );
                }
                if damping >= 1e6 {
                    terminal_reason = "stalled";
                    resume_state = Some(checkpoint_state(
                        &problem,
                        &params,
                        lambdas,
                        stage_index,
                        sweep_index,
                        damping,
                        options,
                        &residual_mask,
                        &recent,
                        accepted_state,
                    ));
                    break;
                }
                continue;
            }
            update_sigma(stage_problem, &mut params, &trial, options);
            certificate = None;
            accepted_state = true;
        }
        if let Some(state) = converge_state {
            recent = state.recent;
            accepted_state = state.accepted_state;
            certificate = state.certificate;
            trust_radius = state.trust_radius;
            positive_trust_radius = state.positive_trust_radius;
            terminal_gradient_scale = state.gradient_scale;
            final_curvature = state.curvature;
            cert_warm = state.cert_warm;
        }
        if resume_state.is_none() && stage.converge && !final_converged {
            terminal_reason = "sweeps";
            if fit_diag() {
                eprintln!(
                    "fit stage {stage_index} not converged after {stage_sweeps} sweeps: history {:?} last_cost {last_cost:?} damping {damping:.3e}",
                    recent
                );
                print_block_gradients(
                    "final", &layout, &problem, &params, options, &blocks, &penalties, &lambdas,
                    &roles,
                );
            }
            resume_state = Some(checkpoint_state(
                &problem,
                &params,
                lambdas,
                stage_index,
                0,
                damping,
                options,
                &residual_mask,
                &recent,
                accepted_state,
            ));
        }
        if stage.converge
            && let Some(workspace) = workspace.as_deref_mut()
        {
            workspace.recycle(blocks);
        }
        if resume_state.is_some() {
            break;
        }
    }
    let has_recipe = images
        .iter()
        .any(|image| image.intent == ImageIntent::Recipe);

    {
        endpoint::operation_started(
            "post-fit-recertification",
            Some(terminal_stage),
            Some(terminal_sweep),
            evaluations,
            sample_evaluations.get(),
            Some(cert_warm.as_deref()),
        )?;
        let report = recertify_native(
            &problem,
            &mut params,
            options,
            &lambdas,
            final_curvature.rows(problem.samples.len()),
            &mut evaluations,
            &mut sample_evaluations,
            &mut cert_warm,
            &mut operator_rows,
            &residual_mask,
            workspace,
        );
        endpoint::operation_completed(
            "post-fit-recertification",
            evaluations,
            sample_evaluations.get(),
            Some(&report),
        )?;
        if !report.certificate.is_certified_stationary() {
            final_converged = false;
        }
        sync_checkpoint_params(&mut resume_state, &params);
        certificate = Some(report);
    }

    let mut sample_exclusions = Vec::new();
    let recipe_result = if has_recipe {
        let mut all_problem = Problem::new_with(images, model.as_ref(), options)?
            .with_frozen_sigma()
            .with_pinned_family_exposure()
            .with_cache_budget_of(&problem);
        let mut all_params =
            carry_params(&problem, &params, &all_problem, &native_positions, images);
        seed_exposure_gauge(&all_problem, &mut all_params, false, false)?;
        let report =
            if certificate.is_some_and(|report| report.certificate.is_certified_stationary()) {
                let excluded = all_problem.screen_pinned_look(&all_params, options)?;
                sample_exclusions = SampleExclusion::pinned_look_domain(excluded);
                refine_recipe(
                    &all_problem,
                    &mut all_params,
                    &problem.modes,
                    options,
                    &lambdas,
                    &mut evaluations,
                    &mut sample_evaluations,
                )?
            } else {
                recipe_unresolved(CertificateTermination::NativeEndpointUncertified)
            };
        if !report.certificate.is_certified_stationary() {
            all_params = carry_params(&problem, &params, &all_problem, &native_positions, images);
        }
        Some((all_problem, all_params, report))
    } else {
        None
    };
    if !final_converged && certificate.is_some() && resume_state.is_none() {
        resume_state = Some(checkpoint_state(
            &problem,
            &params,
            lambdas,
            STAGES.len() - 1,
            0,
            1e-3,
            options,
            &residual_mask,
            &[],
            false,
        ));
    }
    let want_uncertainty = want_uncertainty && final_converged;
    let want_native_response_covariance = want_uncertainty
        && recipe_result
            .as_ref()
            .is_none_or(|(_, _, report)| !report.certificate.is_certified_stationary());

    let mut blocks: Vec<BlockAcc> = STAGES[4]
        .blocks
        .iter()
        .map(|kind| make_block_with_banks(&problem, *kind, ActiveColumns::ALL, HessianBanks::None))
        .collect();
    for block in &mut blocks {
        block.reset();
    }
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(&problem, block))
        .collect();
    let final_pass = problem.pass_summary(
        &params,
        ActiveColumns::ALL,
        &mut blocks,
        !reference_mode,
        false,
        false,
        IntentFilter::All,
    );
    evaluations += 1;
    endpoint::operation_started(
        "uncertainty",
        Some(terminal_stage),
        Some(terminal_sweep),
        evaluations,
        sample_evaluations.get(),
        None,
    )?;
    let uncertainty_columns = ActiveColumns {
        response: problem.terms.iter().any(|terms| !terms.is_empty()),
        ..ActiveColumns::ALL
    };
    let mut uncertainty_blocks = if want_uncertainty {
        let mask = options
            .fit_residual
            .then_some(Cow::Borrowed(&residual_mask));
        Some([make_joint_uncertainty_block(
            &layout,
            uncertainty_columns,
            mask,
        )])
    } else {
        None
    };
    let uncertainty_pass = uncertainty_blocks
        .as_mut()
        .map(|blocks| joint_uncertainty_pass(&problem, &params, uncertainty_columns, blocks))
        .transpose()?;
    if uncertainty_pass.is_some() {
        evaluations += 1;
    }
    let _ = &final_pass.per_image_gradient;
    let (prior_cost, dense_reg) =
        prior_and_reg(&problem, &params, &blocks, &penalties, &lambdas, options);
    let _ = dense_reg;

    let look = params.look();
    let (image_problem, image_params) = recipe_result
        .as_ref()
        .map_or((&problem, &params), |(problem, params, _)| {
            (problem, params)
        });
    let (realization_problem, realization_params) = recipe_result
        .as_ref()
        .filter(|(_, _, report)| report.certificate.is_certified_stationary())
        .map_or((&problem, &params), |(problem, params, _)| {
            (problem, params)
        });
    let clip_k = realization_params.clip_k();
    let mut images_out = Vec::with_capacity(image_problem.images.len());
    for (index, image) in images.iter().enumerate() {
        let nuisance = image_params.image(index);
        images_out.push(ImageNuisances {
            exposure: nuisance[0],
            wb_log_r: nuisance[1],
            wb_log_b: nuisance[2],
            exposure_mode: image.exposure_mode,
            contributor: image.contributor,
            weight: image_problem.images[index].trust,
        });
    }
    let sigma_v = problem
        .contributors
        .iter()
        .enumerate()
        .map(|(index, contributor)| (*contributor, params.sigma(index)))
        .collect::<Vec<_>>();
    let exposure_offsets = problem
        .modes
        .iter()
        .enumerate()
        .map(|(index, mode)| ExposureOffset {
            mode: *mode,
            offset: params.mode_offset(index),
        })
        .collect::<Vec<_>>();

    let density = density::build(&problem, &params, options.density_floor);
    let mut recipe_covariance = None;
    let image_stats = if reference_mode {
        Vec::new()
    } else if let Some((recipe_problem, recipe_params, report)) = &recipe_result {
        let response_uncertainty = want_uncertainty
            && report.certificate.is_certified_stationary()
            && !recipe_problem.parameter_ids.is_empty();
        let mut response_blocks = Vec::new();
        if response_uncertainty {
            recipe_covariance = Some(response_uncertainty_at(
                recipe_problem,
                recipe_params,
                RECIPE_STAGE.active,
                &lambdas,
                options,
            )?);
            evaluations += 1;
        }
        let pass = recipe_problem.pass_summary(
            recipe_params,
            RECIPE_STAGE.active,
            &mut response_blocks,
            true,
            false,
            false,
            RECIPE_STAGE.intents,
        );
        evaluations += 1;
        outlier::score(recipe_problem, &pass, options)
    } else {
        outlier::score(&problem, &final_pass, options)
    };
    let mut grl_precision_ratio = Vec::new();
    let (mut probe_result, covariance) =
        match (uncertainty_blocks.as_mut(), uncertainty_pass.as_ref()) {
            (Some(uncertainty_blocks), Some(uncertainty_pass)) => {
                let uncertainty_penalty = joint_uncertainty_penalty(
                    &problem,
                    &lambdas,
                    &uncertainty_blocks[0],
                    uncertainty_columns.response,
                );
                let block = &uncertainty_blocks[0];
                let scale = uncertainty_pass.active_samples.max(1) as f64
                    / uncertainty_pass.hessian_rows.max(1) as f64;
                let identity = identity_curvature(&layout, block);
                let block_len = block.len();
                for (local, global) in block.params.iter().enumerate() {
                    if layout.g.contains(global)
                        || layout.r.contains(global)
                        || layout.lambda.contains(global)
                    {
                        let data = block.spd_hessian[local * block_len + local] * scale;
                        let prior = identity[local]
                            + lambdas.grl * uncertainty_penalty[local * block_len + local];
                        grl_precision_ratio.push(data / prior.max(1e-12));
                    }
                }
                let covariance = if want_native_response_covariance
                    && uncertainty_columns.response
                    && !problem.parameter_ids.is_empty()
                {
                    Some(uncertainty::response_covariance(
                        &problem,
                        &params,
                        &uncertainty_blocks[0],
                        uncertainty_penalty.clone(),
                        &uncertainty_pass.per_image_gradient,
                        options,
                    ))
                } else {
                    None
                };
                let probes = uncertainty::probe_uncertainty(
                    &problem,
                    &params,
                    &look,
                    uncertainty::scalar_gauge_rows(&problem, &uncertainty_blocks[0]),
                    &mut uncertainty_blocks[0],
                    &uncertainty_penalty,
                    uncertainty_pass.active_samples.max(1) as f64
                        / uncertainty_pass.hessian_rows.max(1) as f64,
                    &lambdas,
                    &uncertainty_pass.per_image_gradient,
                    &density,
                    options,
                    previous,
                    None,
                    None,
                )?;
                (probes, covariance)
            }
            _ => (
                ProbeUncertainty {
                    exposure_origin_sd: None,
                    probes: Vec::new(),
                    ids: Vec::new(),
                    supported_fraction: 0.0,
                },
                None,
            ),
        };
    endpoint::operation_completed("uncertainty", evaluations, sample_evaluations.get(), None)?;
    let final_cost = final_pass.cost;
    // The parent fit's block and pass scratch is complete. Release it before
    // the held-out model-error fits so those fits do not share the peak with
    // the finished parent pass.
    drop(uncertainty_blocks);
    drop(uncertainty_pass);
    drop(blocks);
    drop(penalties);
    drop(final_pass);
    if want_uncertainty && (4..=64).contains(&native.len()) && !probe_result.probes.is_empty() {
        // The published σ includes the same body/image K-fold model-error term the
        // bootstrap path uses, so systematic basis misfit widens support probes.
        let clip_k = params.clip_k();
        let space = problem
            .images
            .first()
            .map_or(looklab_color::RgbSpace::Srgb, |image| image.space);
        match estimate_model_error(&native, &[], model.as_ref(), options, clip_k) {
            Ok(field) => {
                apply_model_error(
                    &mut probe_result,
                    &field,
                    &look,
                    &density,
                    space,
                    options,
                    clip_k,
                    previous,
                );
                crate::uncertainty::unsupport_unreliable(&mut probe_result);
            }
            Err(FitError::NoModelErrorEvidence) => {
                for probe in &mut probe_result.probes {
                    probe.supported_evidence = false;
                    probe.supported = false;
                }
                probe_result.supported_fraction = 0.0;
            }
            // A held-out refit that did not converge is missing evidence, not a measured error.
            Err(FitError::HeldOutRefitNotConverged) => {
                for probe in &mut probe_result.probes {
                    probe.supported_sigma = false;
                    probe.supported_density = false;
                    probe.supported_clusters = false;
                    probe.supported_bias = false;
                    probe.supported_evidence = false;
                    probe.supported = false;
                }
                probe_result.supported_fraction = 0.0;
            }
            Err(FitError::ModelErrorFailed) => {
                for probe in &mut probe_result.probes {
                    probe.supported_evidence = false;
                    probe.supported = false;
                }
                probe_result.supported_fraction = 0.0;
                final_converged = false;
            }
            Err(error) => return Err(error),
        }
    }
    let control_response = if reference_mode {
        None
    } else {
        model.map(|template| {
            let covariance = if recipe_result.is_some() {
                recipe_covariance
            } else {
                covariance
            };
            build_control_response(
                template,
                realization_problem,
                realization_params,
                realization_problem.parameter_ids.clone(),
                covariance,
            )
        })
    };

    let certified = certificate.is_some_and(|report| report.certificate.is_certified_stationary());
    let terminal_stop = if certified {
        "stationary"
    } else {
        terminal_reason
    };
    let terminal_outcome = if certified && final_converged {
        "certified-stationary"
    } else if certified {
        "certified-stationary-unconverged"
    } else {
        match certificate {
            Some(report) => match report.certificate {
                StationarityCertificate::CertifiedStationary { .. } => "certified-stationary",
                StationarityCertificate::CertifiedNonstationary { .. } => "nonconverged",
                StationarityCertificate::Unresolved { .. } => match terminal_reason {
                    "budget" | "stalled" => terminal_reason,
                    _ => "unresolved",
                },
            },
            None => terminal_reason,
        }
    };
    endpoint::record_terminal_params(
        terminal_outcome,
        terminal_stop,
        final_converged,
        terminal_stage,
        terminal_sweep,
        &params,
        &lambdas,
        Some(&residual_mask),
        trust_radius,
        positive_trust_radius,
        terminal_gradient_scale,
        operator_rows,
        &recent,
        certificate.as_ref(),
    )?;

    let mut diagnostics = Diagnostics {
        sweeps: 0,
        evaluations,
        sample_evaluations,
        final_cost: final_cost + prior_cost,
        sigma_v: sigma_v.clone(),
        gcv: lambdas,
        hessian_samples: problem.hessian.len(),
        excluded_samples: problem.excluded_samples,
        excluded_regions: problem.excluded_regions.clone(),
        sample_exclusions,
        operator_rows,
        objective_samples: problem.samples.len(),
        quarantined: image_stats
            .iter()
            .filter(|stat| stat.verdict == Verdict::Quarantine)
            .count(),
        down_weighted: image_stats
            .iter()
            .filter(|stat| stat.verdict == Verdict::DownWeight)
            .count(),
        grl_precision_ratio,
        converged: final_converged,
        stationarity: certificate,
        recipe_stationarity: recipe_result.as_ref().map(|(_, _, report)| *report),
    };
    diagnostics.sweeps = evaluations;
    tracing::info!(
        stage = "single-body",
        terminal_stage,
        terminal_sweep,
        stop = terminal_reason,
        converged = final_converged,
        certificate = ?diagnostics.stationarity.map(|report| report.certificate),
        evaluations,
        "converge stage finished"
    );
    if fit_diag() {
        let report = diagnostics.stationarity;
        let (kind, termination) = match report {
            None => ("none", "none"),
            Some(report) => match report.certificate {
                StationarityCertificate::CertifiedStationary { .. } => ("stationary", "resolved"),
                StationarityCertificate::CertifiedNonstationary { .. } => {
                    ("nonstationary", "resolved")
                }
                StationarityCertificate::Unresolved { termination } => {
                    ("unresolved", termination.label())
                }
            },
        };
        let bounds = report.and_then(|report| report.bounds);
        let lower = match report.map(|report| report.certificate) {
            Some(StationarityCertificate::CertifiedNonstationary { lower }) => {
                format!("{:.9e}", lower.get())
            }
            _ => bounds.map_or_else(
                || "none".to_string(),
                |bounds| format!("{:.9e}", bounds.lower.get()),
            ),
        };
        let upper = match report.map(|report| report.certificate) {
            Some(StationarityCertificate::CertifiedStationary { upper }) => {
                format!("{:.9e}", upper.get())
            }
            _ => bounds.map_or_else(
                || "none".to_string(),
                |bounds| format!("{:.9e}", bounds.upper.get()),
            ),
        };
        let work = report.and_then(|report| report.work);
        let complete = u8::from(work.is_some());
        let dim = work.map_or_else(|| "none".to_string(), |work| work.dim.to_string());
        let residual = work.map_or_else(
            || "none".to_string(),
            |work| work.residual_coordinates.to_string(),
        );
        let iterations =
            work.map_or_else(|| "none".to_string(), |work| work.iterations.to_string());
        let relative = work
            .and_then(|work| work.relative_residual)
            .map_or_else(|| "none".to_string(), |value| format!("{value:.3e}"));
        eprintln!(
            "fit returned certificate kind {kind} scope fullnative lower {lower} upper {upper} complete {complete} dim {dim} residual_coords {residual} iterations {iterations} relative {relative} termination {termination}"
        );
        if options.fit_residual {
            match uncertainty_residual_mask(&problem, &params, ActiveColumns::ALL) {
                Ok(final_mask) => {
                    let mut reference_only = 0;
                    let mut final_only = 0;
                    for (&reference, &final_free) in
                        residual_mask.free().iter().zip(final_mask.free())
                    {
                        reference_only += usize::from(reference && !final_free);
                        final_only += usize::from(!reference && final_free);
                    }
                    eprintln!(
                        "fit residual-frame reference_free {} final_diagnostic_free {} reference_only {reference_only} final_only {final_only}",
                        residual_mask.free().iter().filter(|&&free| free).count(),
                        final_mask.free().iter().filter(|&&free| free).count()
                    );
                }
                Err(error) => eprintln!("fit residual-frame final diagnostic unavailable: {error}"),
            }
        }
    }

    if let Some(state) = &mut resume_state {
        state.trust_radius = trust_radius;
        state.positive_trust_radius = positive_trust_radius;
        state.plateau.curvature = final_curvature;
    }

    Ok((
        FitResult {
            look,
            output_space: problem
                .images
                .first()
                .map_or(looklab_color::RgbSpace::Srgb, |image| image.space),
            images: images_out,
            realization: Realization {
                clip_k,
                exposure_offsets,
            },
            lambdas,
            probes: probe_result,
            density,
            image_stats,
            diagnostics,
            control_response,
            excluded,
        },
        resume_state,
    ))
}

enum FinalOutcome {
    Accepted(Box<PassOutput>),
    /// The complete upper-bound certificate is at or below the stationarity threshold and
    /// the candidate does not increase the objective.
    Stationary(StationarityReport),
    /// The conditional `log sigma` moved, so the linearization is stale.
    SigmaRefresh,
    /// The stationary certificate could not resolve.
    Unresolved(StationarityReport),
    Budget,
    Stalled,
    Endpoint(FitError),
}

impl FinalOutcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Accepted(_) => "accepted",
            Self::Stationary(_) => "stationary",
            Self::SigmaRefresh => "sigma-refresh",
            Self::Unresolved(_) => "unresolved",
            Self::Budget => "budget",
            Self::Stalled => "stalled",
            Self::Endpoint(_) => "endpoint-error",
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn final_stage_step(
    layout: &Layout,
    problem: &Problem,
    stage_problem: &Problem,
    stage: &Stage,
    options: &FitOptions,
    params: &mut Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    roles: &[Role],
    pass: &PassOutput,
    data_scale: f64,
    cost: f64,
    radius: &mut Option<crate::TrustRadius>,
    positive_radius: &mut Option<crate::TrustRadius>,
    memory: &mut StepMemory,
    trace: &mut StepTrace,
    gradient_scale: &mut Option<f64>,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    samples_per_pass: usize,
    stage_index: usize,
    sweep_index: usize,
    history: usize,
    scratch: &mut FinalScratch,
    cert_warm: &mut Option<Vec<f64>>,
    mask: &ResidualMask,
    residual_active: bool,
) -> FinalOutcome {
    let model = match JointModel::new_with_payload(
        layout,
        problem,
        params,
        options,
        blocks,
        penalties,
        lambdas,
        roles,
        pass,
        data_scale,
        false,
        false,
        mask,
        ToneBasis::Realized,
        ordinary_rows::CachePayload::Analytic,
    ) {
        Ok(model) => model,
        Err(failure) => {
            if fit_diag() {
                eprintln!(
                    "fit stage {stage_index} sweep {sweep_index} joint model failed: {}",
                    failure.label()
                );
            }
            return FinalOutcome::Stalled;
        }
    };
    if let Err(error) = endpoint::operation_started(
        "analytic-positive-solve",
        Some(stage_index),
        Some(sweep_index),
        *evaluations,
        sample_evaluations.get(),
        None,
    ) {
        return FinalOutcome::Endpoint(error);
    }
    let outcome = analytic_attempts(
        &model,
        layout,
        problem,
        stage_problem,
        stage,
        options,
        params,
        blocks,
        penalties,
        lambdas,
        pass,
        cost,
        radius,
        positive_radius,
        memory,
        trace,
        gradient_scale,
        evaluations,
        sample_evaluations,
        samples_per_pass,
        stage_index,
        sweep_index,
        history,
        scratch,
        cert_warm,
        mask,
        residual_active,
    );
    let certificate = match &outcome {
        FinalOutcome::Stationary(report) => Some(report),
        _ => None,
    };
    if let Err(error) = endpoint::operation_completed(
        "analytic-positive-solve",
        *evaluations,
        sample_evaluations.get(),
        certificate,
    ) {
        return FinalOutcome::Endpoint(error);
    }
    outcome
}

fn stationary_outcome(
    problem: &Problem,
    params: &mut Params,
    pass: &PassOutput,
    options: &FitOptions,
    model: &JointModel<'_>,
    cert_warm: &mut Option<Vec<f64>>,
) -> Option<FinalOutcome> {
    let report = match certified_stationary(model, cert_warm) {
        Ok(report) => report?,
        Err(error) => return Some(FinalOutcome::Endpoint(error)),
    };
    Some(
        match conditional_sigma_state(problem, params, pass, options) {
            SigmaState::Settled => FinalOutcome::Stationary(report),
            SigmaState::Refresh => FinalOutcome::SigmaRefresh,
            SigmaState::Unresolved(termination) => FinalOutcome::Unresolved(StationarityReport {
                origin: CertificateOrigin::FinalStage,
                certificate: StationarityCertificate::Unresolved { termination },
                work: None,
                bounds: None,
            }),
        },
    )
}

/// Whether the conditional sigma root is part of the visited objective.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SigmaPolicy {
    /// Single-body fit: `log sigma` is a free coordinate refreshed at each linearization.
    Live,
    /// Conditional Look solve: the caller owns sigma and it stays fixed.
    Frozen,
}

impl SigmaPolicy {
    fn stage_label(self) -> &'static str {
        match self {
            Self::Live => "single-body",
            Self::Frozen => "conditional-look",
        }
    }
}

impl RefinementCurvature {
    fn rows(self, samples: usize) -> HessianRows {
        if self == Self::Full || samples <= FULL_ROW_LIMIT {
            HessianRows::All
        } else {
            HessianRows::Retained
        }
    }

    fn observe(&mut self, ratio: f64) {
        if ratio >= 0.6 {
            *self = Self::Sampled;
            return;
        }
        // A single poor prediction can come from nonlinearity even with exact curvature.
        *self = match *self {
            Self::Sampled => Self::WeakGain(1),
            Self::WeakGain(count) if count < 3 => Self::WeakGain(count + 1),
            _ => Self::Full,
        };
    }
}

/// State the converge-stage driver carries between sweeps.
#[derive(Default)]
struct ConvergeState {
    recent: Vec<f64>,
    accepted_state: bool,
    certificate: Option<StationarityReport>,
    curvature: RefinementCurvature,
    trust_radius: Option<crate::TrustRadius>,
    positive_trust_radius: Option<crate::TrustRadius>,
    radius_memory: StepMemory,
    gradient_scale: Option<f64>,
    cert_warm: Option<Vec<f64>>,
    scratch: FinalScratch,
}

/// What one converge sweep decided.
enum ConvergeOutcome {
    /// The sweep moved or pinned the state; run the next sweep.
    Continue,
    /// `final_stage_step` returned a certified stationary state.
    Stationary(StationarityReport),
    /// The plateau check certified stationarity.
    Converged(StationarityReport),
    /// The linearization left the evaluator domain before any step.
    Infeasible,
    /// The plateau check could not resolve the conditional sigma state.
    PlateauUnresolved(StationarityReport),
    Budget,
    Stalled,
    Unresolved(StationarityReport),
}

/// Standalone fitting has a fixed reference coordinate frame; conditional
/// solves keep their existing state-dependent support and infeasibility policy.
#[derive(Clone, Copy)]
enum InfeasiblePolicy<'a> {
    Standalone(&'a ResidualMask),
    Report,
}

/// One converge-stage sweep: analytic pass, residual mask, plateau certificate, joint step.
#[allow(clippy::too_many_arguments)]
fn converge_sweep(
    layout: &Layout,
    problem: &Problem,
    stage_problem: &Problem,
    stage: &Stage,
    options: &FitOptions,
    params: &mut Params,
    blocks: &mut [BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    roles: &[Role],
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    samples_per_pass: usize,
    stage_index: usize,
    sweep_index: usize,
    damping: f64,
    operator_rows: &mut usize,
    state: &mut ConvergeState,
    sigma: SigmaPolicy,
    infeasible: InfeasiblePolicy<'_>,
    diag: &str,
) -> Result<ConvergeOutcome> {
    if sample_evaluations.get() as f64 + 2.0 * samples_per_pass as f64 > options.sweep_budget {
        return Ok(ConvergeOutcome::Budget);
    }
    if stage.active.response && ToneIncrements::new(problem).project(&mut params.theta) {
        state.recent.clear();
        state.certificate = None;
        state.accepted_state = false;
        state.trust_radius = None;
        state.positive_trust_radius = None;
        state.radius_memory = StepMemory::default();
        state.gradient_scale = None;
        state.cert_warm = None;
    }
    *sample_evaluations += samples_per_pass;
    for block in blocks.iter_mut() {
        block.reset();
    }
    let rows = state.curvature.rows(stage_problem.samples.len());
    let pass = stage_problem.pass_with_analytic_rows(
        params,
        stage.active,
        blocks,
        false,
        false,
        stage.neutral,
        stage.intents,
        rows,
    );
    *evaluations += 1;
    *operator_rows = pass.hessian_rows;
    if pass.infeasible {
        return Ok(match infeasible {
            InfeasiblePolicy::Report => ConvergeOutcome::Infeasible,
            InfeasiblePolicy::Standalone(_) => ConvergeOutcome::Stalled,
        });
    }
    let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
    let residual_active = blocks.iter().any(|block| block.kind == BlockKind::Residual);
    let mask = match infeasible {
        InfeasiblePolicy::Standalone(mask) => Cow::Borrowed(mask),
        InfeasiblePolicy::Report => ResidualMask::from_pass(&pass),
    };
    if matches!(infeasible, InfeasiblePolicy::Report)
        && residual_active
        && mask.has_pinned_value(&params.theta[layout.residual.clone()])
    {
        if !pin_residual_trial(
            problem,
            params,
            &mask,
            &mut FeasibilityBudget::Spent {
                spent: sample_evaluations,
                limit: options.sweep_budget,
            },
            evaluations,
        )? {
            return Ok(ConvergeOutcome::Stalled);
        }
        tracing::info!(
            stage = sigma.stage_label(),
            stage_index,
            sweep = sweep_index,
            outcome = "residual-pin",
            "converge sweep"
        );
        state.certificate = None;
        state.accepted_state = true;
        return Ok(ConvergeOutcome::Continue);
    }
    let cost = pass.cost + total_cost(problem, params, blocks, penalties, lambdas, options);
    if state.accepted_state {
        state.recent.push(cost);
        if state.recent.len() > 5 {
            state.recent.remove(0);
        }
        state.accepted_state = false;
    }
    if fit_diag() {
        eprintln!(
            "{diag}fit stage {stage_index} sweep {sweep_index} cost {cost:.12e} history {} damping {damping:.3e} active {} hessian {} scale {hessian_scale:.6}",
            state.recent.len(),
            pass.active_samples,
            pass.hessian_rows
        );
        print_cost_breakdown(problem, params, blocks, penalties, lambdas, options, &pass);
        print_block_gradients(
            "current", layout, problem, params, options, blocks, penalties, lambdas, roles,
        );
    }
    if converged(&state.recent) {
        if sigma == SigmaPolicy::Live {
            match conditional_sigma_state(problem, params, &pass, options) {
                SigmaState::Settled => {}
                SigmaState::Refresh => {
                    state.certificate = None;
                    state.accepted_state = true;
                    return Ok(ConvergeOutcome::Continue);
                }
                SigmaState::Unresolved(termination) => {
                    let report = StationarityReport {
                        origin: CertificateOrigin::FinalStage,
                        certificate: StationarityCertificate::Unresolved { termination },
                        work: None,
                        bounds: None,
                    };
                    state.certificate = Some(report);
                    return Ok(ConvergeOutcome::PlateauUnresolved(report));
                }
            }
        }
        let report = match state.certificate {
            Some(report) => report,
            None => {
                endpoint::operation_started(
                    "final-stage-certificate",
                    Some(stage_index),
                    Some(sweep_index),
                    *evaluations,
                    sample_evaluations.get(),
                    Some(state.cert_warm.as_deref()),
                )?;
                let report = stationarity_bound(
                    layout,
                    problem,
                    params,
                    options,
                    blocks,
                    penalties,
                    lambdas,
                    roles,
                    &pass,
                    hessian_scale,
                    &mut state.cert_warm,
                    &mask,
                    CertificateOrigin::FinalStage,
                );
                endpoint::operation_completed(
                    "final-stage-certificate",
                    *evaluations,
                    sample_evaluations.get(),
                    Some(&report),
                )?;
                report
            }
        };
        if fit_diag() {
            eprintln!(
                "{diag}fit stage {stage_index} sweep {sweep_index} plateau threshold {STATIONARY_DECREMENT_NATS:.3e}"
            );
            print_block_gradients(
                "plateau", layout, problem, params, options, blocks, penalties, lambdas, roles,
            );
        }
        let stationary = report.certificate.is_certified_stationary();
        state.certificate = Some(report);
        if stationary {
            return Ok(ConvergeOutcome::Converged(report));
        }
    }
    if fit_diag() && !diag.is_empty() {
        eprintln!(
            "{diag}joint attempt stage {stage_index} sweep {sweep_index} cost {cost:.12e} radius {} gradient_reference {}",
            state.trust_radius.map_or(f64::NAN, |radius| radius.get()),
            state.gradient_scale.unwrap_or(f64::NAN)
        );
    }
    let mut trace = StepTrace::default();
    let outcome = final_stage_step(
        layout,
        problem,
        stage_problem,
        stage,
        options,
        params,
        blocks,
        penalties,
        lambdas,
        roles,
        &pass,
        hessian_scale,
        cost,
        &mut state.trust_radius,
        &mut state.positive_trust_radius,
        &mut state.radius_memory,
        &mut trace,
        &mut state.gradient_scale,
        evaluations,
        sample_evaluations,
        samples_per_pass,
        stage_index,
        sweep_index,
        state.recent.len(),
        &mut state.scratch,
        &mut state.cert_warm,
        &mask,
        residual_active,
    );
    tracing::info!(
        stage = sigma.stage_label(),
        stage_index,
        sweep = sweep_index,
        cost,
        curvature_rows = pass.hessian_rows,
        trust_radius = state.trust_radius.map_or(f64::NAN, |radius| radius.get()),
        positive_trust_radius = state
            .positive_trust_radius
            .map_or(f64::NAN, |radius| radius.get()),
        model = trace.model(),
        step = trace.step(),
        ratio = trace.ratio,
        metric_norm = trace.metric_norm,
        feasible = trace.feasible,
        rejected_attempts = trace.rejected,
        outcome = outcome.label(),
        "converge sweep"
    );
    if fit_diag() && !diag.is_empty() {
        eprintln!(
            "{diag}joint outcome {} radius {} gradient_reference {}",
            outcome.label(),
            state.trust_radius.map_or(f64::NAN, |radius| radius.get()),
            state.gradient_scale.unwrap_or(f64::NAN)
        );
    }
    match outcome {
        FinalOutcome::Accepted(trial) => {
            if sigma == SigmaPolicy::Live {
                update_sigma(stage_problem, params, &trial, options);
            }
            endpoint::record_accepted(
                stage_index,
                sweep_index,
                params,
                lambdas,
                &mask,
                state.trust_radius,
                state.positive_trust_radius,
                state.gradient_scale,
                *operator_rows,
                &state.recent,
                None,
            )?;
            state.certificate = None;
            state.accepted_state = true;
            if matches!(rows, HessianRows::Retained) && pass.hessian_rows < pass.active_samples {
                state.curvature.observe(trace.ratio);
                if state.curvature == RefinementCurvature::Full {
                    state.trust_radius = None;
                    state.positive_trust_radius = None;
                    state.radius_memory = StepMemory::default();
                    state.cert_warm = None;
                    tracing::info!(
                        stage = sigma.stage_label(),
                        stage_index,
                        sweep = sweep_index,
                        "promoting refinement to full curvature"
                    );
                }
            }
            Ok(ConvergeOutcome::Continue)
        }
        FinalOutcome::Stationary(report) => {
            state.certificate = Some(report);
            state.accepted_state = true;
            Ok(ConvergeOutcome::Stationary(report))
        }
        FinalOutcome::SigmaRefresh => {
            state.certificate = None;
            state.accepted_state = true;
            Ok(ConvergeOutcome::Continue)
        }
        FinalOutcome::Unresolved(report) => {
            state.certificate = Some(report);
            Ok(ConvergeOutcome::Unresolved(report))
        }
        FinalOutcome::Budget => Ok(ConvergeOutcome::Budget),
        FinalOutcome::Stalled => Ok(ConvergeOutcome::Stalled),
        FinalOutcome::Endpoint(error) => Err(error),
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppliedStep {
    TrustRegion,
    Cauchy,
    Positive,
}

impl AppliedStep {
    fn label(self) -> &'static str {
        match self {
            Self::TrustRegion => "tr",
            Self::Cauchy => "cauchy",
            Self::Positive => "positive",
        }
    }
}

/// The trust-region or Cauchy candidate that wins the ordinary predicted-decrease ranking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrdinaryStep {
    TrustRegion,
    Cauchy,
}

impl From<OrdinaryStep> for AppliedStep {
    fn from(step: OrdinaryStep) -> Self {
        match step {
            OrdinaryStep::TrustRegion => Self::TrustRegion,
            OrdinaryStep::Cauchy => Self::Cauchy,
        }
    }
}

/// Whether `candidate` is a finite decrease strictly larger than `current`.
fn strictly_larger_decrease(candidate: f64, current: f64) -> bool {
    candidate.is_finite() && (!current.is_finite() || candidate > current)
}

/// Per-attempt Hessian-product allowance for the analytic model; the remainder is reserved
/// for its Cauchy gradient and realized applied-step products.
const ANALYTIC_WORK_LIMIT: usize = JOINT_CG_LIMIT - JOINT_CG_LIMIT / 2 - 4;

/// Per-attempt Hessian-product allowance for the positive model, reserving its realized
/// applied-step product.
const POSITIVE_WORK_LIMIT: usize = JOINT_CG_LIMIT / 2 - 1;

/// One model's candidate after evaluation on the true objective.
struct AttemptCandidate {
    step: AppliedStep,
    cost: f64,
    feasible: bool,
    prediction: f64,
    metric_norm: f64,
    diagnostics: Option<SolveDiagnostics>,
    candidate: PassOutput,
}

impl AttemptCandidate {
    fn evidence(&self, cost: f64) -> RadiusEvidence {
        RadiusEvidence {
            ratio: realized_ratio(cost, self.cost, self.prediction),
            metric_norm: self.metric_norm,
            acceptable: candidate_passes(cost, self.cost, self.prediction, self.feasible),
        }
    }
}

/// A subproblem's reported state for the accepted-trial line.
#[derive(Clone, Copy, Debug)]
struct SolveDiagnostics {
    iterations: usize,
    relative_residual: f64,
    termination: &'static str,
}

/// The converge sweep's step attempts, for its log line.
#[derive(Clone, Copy, Debug)]
struct StepTrace {
    /// Step of the last evaluated attempt.
    applied: Option<AppliedStep>,
    ratio: f64,
    metric_norm: f64,
    feasible: bool,
    rejected: usize,
}

impl Default for StepTrace {
    fn default() -> Self {
        Self {
            applied: None,
            ratio: f64::NAN,
            metric_norm: f64::NAN,
            feasible: false,
            rejected: 0,
        }
    }
}

impl StepTrace {
    fn model(&self) -> &'static str {
        match self.applied {
            Some(AppliedStep::Positive) => "positive",
            Some(_) => "analytic",
            None => "none",
        }
    }

    fn step(&self) -> &'static str {
        self.applied.map_or("none", AppliedStep::label)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct RealizedTrace {
    step: AppliedStep,
    cost: f64,
    feasible: bool,
    prediction: f64,
    evidence: RadiusEvidence,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct AttemptTrace {
    cost: f64,
    applied: AppliedStep,
    analytic: Option<RealizedTrace>,
    positive: Option<RealizedTrace>,
}

#[cfg(test)]
std::thread_local! {
    static POSITIVE_WORK_LIMIT_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static LAST_ATTEMPT: std::cell::Cell<Option<AttemptTrace>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn positive_work_limit() -> usize {
    POSITIVE_WORK_LIMIT_OVERRIDE
        .with(|slot| slot.get())
        .unwrap_or(POSITIVE_WORK_LIMIT)
}

#[cfg(not(test))]
fn positive_work_limit() -> usize {
    POSITIVE_WORK_LIMIT
}

#[cfg(test)]
fn record_attempt(trace: AttemptTrace) {
    LAST_ATTEMPT.with(|slot| slot.set(Some(trace)));
}

#[cfg(test)]
fn last_attempt() -> Option<AttemptTrace> {
    LAST_ATTEMPT.with(|slot| slot.get())
}

#[cfg(test)]
fn set_positive_work_limit(value: Option<usize>) {
    POSITIVE_WORK_LIMIT_OVERRIDE.with(|slot| slot.set(value));
}

/// The realized objective of one model's candidate, before the objective pick.
#[derive(Clone, Copy, Debug)]
struct RealizedCandidate {
    step: AppliedStep,
    cost: f64,
    feasible: bool,
}

/// Picks the feasible candidate with the lower realized objective; ties keep the analytic one.
fn objective_pick(
    cost: f64,
    analytic: Option<RealizedCandidate>,
    positive: Option<RealizedCandidate>,
) -> Option<AppliedStep> {
    match (analytic, positive) {
        (Some(analytic), Some(positive)) => {
            let analytic_decrease = cost - analytic.cost;
            let positive_decrease = cost - positive.cost;
            if positive.feasible
                && (!analytic.feasible
                    || strictly_larger_decrease(positive_decrease, analytic_decrease))
            {
                Some(positive.step)
            } else {
                Some(analytic.step)
            }
        }
        (Some(analytic), None) => Some(analytic.step),
        (None, Some(positive)) => Some(positive.step),
        (None, None) => None,
    }
}

/// Next radius of one model after an attempt; `evidence` is `None` when it produced no candidate.
fn adapt_trust_radius(
    radius: Option<crate::TrustRadius>,
    memory: &mut RadiusMemory,
    evidence: Option<RadiusEvidence>,
) -> Option<crate::TrustRadius> {
    radius.map(|current| memory.adapt(current, evidence))
}

fn realized_ratio(cost: f64, trial_cost: f64, prediction: f64) -> f64 {
    (cost - trial_cost) / prediction
}

/// The acceptance rule shared by both step models.
fn candidate_passes(cost: f64, trial_cost: f64, prediction: f64, feasible: bool) -> bool {
    feasible
        && trial_cost.is_finite()
        && cost - trial_cost > 1e-12 * cost.abs().max(1.0)
        && realized_ratio(cost, trial_cost, prediction) >= 1e-4
}

#[allow(clippy::too_many_arguments)]
fn evaluate_trial(
    stage_problem: &Problem,
    problem: &Problem,
    stage: &Stage,
    params: &Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    options: &FitOptions,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    samples_per_pass: usize,
) -> Option<(PassOutput, f64)> {
    if sample_evaluations.get() as f64 + samples_per_pass as f64 > options.sweep_budget {
        return None;
    }
    let candidate = stage_problem.pass(
        params,
        stage.active,
        &mut [],
        false,
        false,
        stage.neutral,
        stage.intents,
    );
    *evaluations += 1;
    *sample_evaluations += samples_per_pass;
    let trial_cost =
        candidate.cost + total_cost(problem, params, blocks, penalties, lambdas, options);
    Some((candidate, trial_cost))
}

/// One candidate from the positive Gauss-Newton trust region.
#[derive(Clone, Copy, Debug)]
struct PositiveStep {
    prediction: f64,
    metric_norm: f64,
    diagnostics: SolveDiagnostics,
}

/// Whether a positive subproblem produced a candidate, can retry, or cannot.
#[derive(Clone, Copy, Debug)]
enum PositiveAttempt {
    Step(PositiveStep),
    Retryable,
    Fatal,
}

#[allow(clippy::too_many_arguments)]
fn positive_attempt(
    model: &JointModel<'_>,
    layout: &Layout,
    params: &Params,
    gradient: &[f64],
    diagonal: &[f64],
    radius: &mut Option<crate::TrustRadius>,
    tolerance: f64,
    work_limit: usize,
    mask: &ResidualMask,
    residual_active: bool,
    stage_index: usize,
    sweep_index: usize,
    attempt: usize,
    preconditioner: &JointSolve,
    coordinates: crate::trust_region::BoxedCoordinates<'_>,
    solver: &mut crate::trust_region::BoundedScratch,
    effective: &mut [f64],
    product: &mut [f64],
    trial: &mut Option<Params>,
    coupled: &mut CoupledScratch,
) -> PositiveAttempt {
    use crate::trust_region::{TrustRegionError, TrustRegionTermination};

    let Some(current_radius) = *radius else {
        return PositiveAttempt::Fatal;
    };
    let outcome = crate::trust_region::solve_bounded(
        gradient,
        diagonal,
        current_radius,
        work_limit,
        tolerance,
        coordinates,
        |direction, out| {
            model.apply_positive(direction, out);
            Ok::<(), ()>(())
        },
        |residual, out| preconditioner.precondition_coupled(model, residual, out, coupled),
        solver,
    );
    let solution = match outcome {
        Ok(solution) => solution,
        Err(failure) => {
            if fit_diag() {
                eprintln!(
                    "fit stage {stage_index} sweep {sweep_index} positive solve failed {failure:?} radius {:.3e} attempt {attempt}",
                    current_radius.get()
                );
            }
            return if matches!(
                failure,
                TrustRegionError::WorkLimit { .. } | TrustRegionError::Breakdown
            ) {
                PositiveAttempt::Retryable
            } else {
                PositiveAttempt::Fatal
            };
        }
    };
    if solution.termination == TrustRegionTermination::ZeroGradient {
        return PositiveAttempt::Fatal;
    }
    effective.copy_from_slice(solution.step);
    let trial_params = trial.get_or_insert_with(|| params.clone());
    trial_params.theta.copy_from_slice(&params.theta);
    model.tone_increments.land(
        layout,
        &model.globals,
        &params.theta,
        &mut trial_params.theta,
        effective.iter().copied(),
    );
    if residual_active {
        mask.pin(&mut trial_params.theta[layout.residual.clone()]);
    }
    model.tone_increments.applied_step(
        &model.globals,
        &params.theta,
        &trial_params.theta,
        effective,
    );
    if effective.iter().all(|value| *value == 0.0) {
        return PositiveAttempt::Fatal;
    }
    model.apply_positive(effective, product);
    let prediction = match crate::trust_region::predicted_decrease(gradient, effective, product) {
        Some(value) if value > 0.0 => value,
        _ => return PositiveAttempt::Fatal,
    };
    PositiveAttempt::Step(PositiveStep {
        prediction,
        metric_norm: solution.metric_norm,
        diagnostics: SolveDiagnostics {
            iterations: solution.iterations + 1,
            relative_residual: solution.relative_residual,
            termination: match solution.termination {
                TrustRegionTermination::Stationary => "interior",
                TrustRegionTermination::Boundary => "boundary",
                TrustRegionTermination::NegativeCurvature => "negative",
                TrustRegionTermination::ZeroGradient => "zero",
            },
        },
    })
}

#[allow(clippy::too_many_arguments)]
fn analytic_attempts(
    model: &JointModel<'_>,
    layout: &Layout,
    problem: &Problem,
    stage_problem: &Problem,
    stage: &Stage,
    options: &FitOptions,
    params: &mut Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    pass: &PassOutput,
    cost: f64,
    radius: &mut Option<crate::TrustRadius>,
    positive_radius: &mut Option<crate::TrustRadius>,
    memory: &mut StepMemory,
    trace: &mut StepTrace,
    gradient_scale: &mut Option<f64>,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    samples_per_pass: usize,
    stage_index: usize,
    sweep_index: usize,
    history: usize,
    scratch: &mut FinalScratch,
    cert_warm: &mut Option<Vec<f64>>,
    mask: &ResidualMask,
    residual_active: bool,
) -> FinalOutcome {
    use crate::trust_region::{TrustRegionError, TrustRegionTermination};

    let full = match AnalyticModel::new(model, pass, params, model.residual_data_scale) {
        Ok(full) => full,
        Err(failure) => {
            if fit_diag() {
                eprintln!(
                    "fit analytic model failed ({}) {failure:?}",
                    failure.label()
                );
            }
            return FinalOutcome::Stalled;
        }
    };
    if let Err(failure) = full.prepare(scratch) {
        if fit_diag() {
            eprintln!(
                "fit analytic workspace failed ({}) {failure:?}",
                failure.label()
            );
        }
        return FinalOutcome::Stalled;
    }
    let norm = model
        .rhs
        .iter()
        .fold(0.0, |norm, value| libm::hypot(norm, *value));
    if norm == 0.0 {
        return stationary_outcome(problem, params, pass, options, model, cert_warm)
            .unwrap_or(FinalOutcome::Stalled);
    }
    let reference = *gradient_scale.get_or_insert(norm.max(1e-300));
    let tolerance = (0.02 * norm / reference).clamp(1e-3, 0.02);
    let preconditioner = match JointSolve::new(model, 0.0) {
        Ok(preconditioner) => preconditioner,
        Err(failure) => {
            if fit_diag() {
                eprintln!("fit analytic preconditioner failed ({})", failure.label());
            }
            return FinalOutcome::Stalled;
        }
    };
    scratch.values.clear();
    scratch.values.extend(
        model
            .globals
            .iter()
            .map(|global| model.tone_increments.value(&params.theta, *global)),
    );
    scratch.bounds.clear();
    scratch.bounds.extend(
        model
            .globals
            .iter()
            .map(|global| model.tone_increments.bound(layout, *global)),
    );
    // `P M⁻¹ P g`, with `P` zeroing every coordinate on a bound: `M⁻¹` can push one outward
    // even when `g` does not, and projecting the Cauchy ray would then clip that part off.
    let on_bound = |index: usize| {
        scratch.bounds[index].is_some_and(|bound| {
            scratch.values[index] <= bound.lower || scratch.values[index] >= bound.upper
        })
    };
    scratch.free_gradient.clear();
    scratch.free_gradient.extend(
        scratch
            .gradient
            .iter()
            .enumerate()
            .map(|(index, slope)| if on_bound(index) { 0.0 } else { *slope }),
    );
    if let Err(failure) = preconditioner.precondition_coupled(
        model,
        &scratch.free_gradient,
        &mut scratch.preconditioned_gradient,
        &mut scratch.coupled,
    ) {
        if fit_diag() {
            eprintln!(
                "fit analytic preconditioned gradient failed ({})",
                failure.label()
            );
        }
        return FinalOutcome::Stalled;
    }
    for (index, value) in scratch.preconditioned_gradient.iter_mut().enumerate() {
        if on_bound(index) {
            *value = 0.0;
        }
    }
    // `‖M⁻¹g‖_M`, the length of the preconditioned Newton step.
    let initial = libm::sqrt(crate::solve::dot(
        &scratch.gradient,
        &scratch.preconditioned_gradient,
    ));
    if radius.is_none() {
        *radius = crate::TrustRadius::checked(initial.max(1.0));
    }
    if positive_radius.is_none() {
        *positive_radius = crate::TrustRadius::checked(initial.max(1.0));
    }
    let FinalScratch {
        hessian,
        solver,
        positive_solver,
        gradient,
        diagonal,
        values,
        bounds,
        effective,
        product,
        cauchy_effective,
        cauchy_product,
        positive_effective,
        positive_product,
        free_gradient: _,
        preconditioned_gradient,
        coupled,
        trial,
        cauchy_trial,
        positive_trial,
    } = scratch;
    let coordinates = crate::trust_region::BoxedCoordinates {
        values: &values[..],
        bounds: &bounds[..],
    };
    if let Some(trial) = trial.as_mut() {
        trial.theta.copy_from_slice(&params.theta);
    }
    if let Some(trial) = cauchy_trial.as_mut() {
        trial.theta.copy_from_slice(&params.theta);
    }
    let trial_params = trial.get_or_insert_with(|| params.clone());
    let cauchy_params = cauchy_trial.get_or_insert_with(|| params.clone());
    let cauchy_ray = std::cell::OnceCell::new();
    let mut analytic_exhausted = false;
    let mut recorded_analytic_diagnostics = None;
    for attempt in 1..=12 {
        let Some(current_radius) = *radius else {
            return FinalOutcome::Stalled;
        };
        let positive_current_radius = *positive_radius;
        if sample_evaluations.get() as f64 + samples_per_pass as f64 > options.sweep_budget {
            return FinalOutcome::Budget;
        }
        let mut analytic_retryable = false;
        let mut analytic_diagnostics = recorded_analytic_diagnostics;
        let mut analytic = None;
        if !analytic_exhausted {
            analytic = 'analytic: {
                // Reserve the Cauchy gradient product and both realized applied-step products.
                let outcome = crate::trust_region::solve_bounded(
                    gradient,
                    diagonal,
                    current_radius,
                    ANALYTIC_WORK_LIMIT,
                    tolerance,
                    coordinates,
                    |direction, out| full.apply(direction, out, hessian),
                    |residual, out| {
                        preconditioner.precondition_coupled(model, residual, out, coupled)
                    },
                    solver,
                );
                let solution = match outcome {
                    Ok(solution) => solution,
                    Err(failure) => {
                        if fit_diag() {
                            eprintln!(
                                "fit stage {stage_index} sweep {sweep_index} analytic solve failed {failure:?} radius {:.3e} attempt {attempt}",
                                current_radius.get()
                            );
                        }
                        analytic_retryable = matches!(
                            failure,
                            TrustRegionError::WorkLimit { .. } | TrustRegionError::Breakdown
                        );
                        break 'analytic None;
                    }
                };
                if solution.termination == TrustRegionTermination::ZeroGradient {
                    return stationary_outcome(problem, params, pass, options, model, cert_warm)
                        .unwrap_or(FinalOutcome::Stalled);
                }
                effective.copy_from_slice(solution.step);
                analytic_diagnostics = Some(SolveDiagnostics {
                    iterations: solution.iterations,
                    relative_residual: solution.relative_residual,
                    termination: match solution.termination {
                        TrustRegionTermination::Stationary => "interior",
                        TrustRegionTermination::Boundary => "boundary",
                        TrustRegionTermination::NegativeCurvature => "negative",
                        TrustRegionTermination::ZeroGradient => "zero",
                    },
                });
                model.tone_increments.land(
                    layout,
                    &model.globals,
                    &params.theta,
                    &mut trial_params.theta,
                    effective.iter().copied(),
                );
                if residual_active {
                    mask.pin(&mut trial_params.theta[layout.residual.clone()]);
                }
                model.tone_increments.applied_step(
                    &model.globals,
                    &params.theta,
                    &trial_params.theta,
                    effective,
                );
                let tr_zero = effective.iter().all(|value| *value == 0.0);
                let tr_eligible = solution.termination != TrustRegionTermination::Stationary
                    || solution.relative_residual <= tolerance;
                let mut products = 0usize;
                let tr_prediction = if tr_zero || !tr_eligible {
                    None
                } else {
                    if let Err(failure) = full.apply(effective, product, hessian) {
                        if fit_diag() {
                            eprintln!(
                                "fit analytic applied-step curvature failed ({}) {failure:?}",
                                failure.label()
                            );
                        }
                        break 'analytic None;
                    }
                    products += 1;
                    match crate::trust_region::predicted_decrease(gradient, effective, product) {
                        Some(value) if value > 0.0 => Some(value),
                        Some(_) => None,
                        None => break 'analytic None,
                    }
                };
                let ray = cauchy_ray.get_or_init(|| {
                    products += 1;
                    full.apply(preconditioned_gradient, cauchy_product, hessian)
                        .map(|()| {
                            crate::trust_region::CauchyRay::preconditioned(
                                gradient,
                                preconditioned_gradient,
                                cauchy_product,
                            )
                        })
                });
                let ray = match ray {
                    Ok(ray) => *ray,
                    Err(failure) => {
                        if fit_diag() {
                            eprintln!(
                                "fit analytic Cauchy gradient curvature failed ({}) {failure:?}",
                                failure.label()
                            );
                        }
                        break 'analytic None;
                    }
                };
                let mut cauchy_metric_norm = None;
                let cauchy_prediction = if let Some((ray, alpha)) =
                    ray.and_then(|ray| ray.step_length(current_radius).map(|alpha| (ray, alpha)))
                {
                    model.tone_increments.land(
                        layout,
                        &model.globals,
                        &params.theta,
                        &mut cauchy_params.theta,
                        preconditioned_gradient.iter().map(|value| -alpha * value),
                    );
                    if residual_active {
                        mask.pin(&mut cauchy_params.theta[layout.residual.clone()]);
                    }
                    model.tone_increments.applied_step(
                        &model.globals,
                        &params.theta,
                        &cauchy_params.theta,
                        cauchy_effective,
                    );
                    if cauchy_effective.iter().all(|value| *value == 0.0) {
                        None
                    } else {
                        cauchy_metric_norm = Some(ray.metric_length(alpha));
                        if let Err(failure) = full.apply(cauchy_effective, cauchy_product, hessian)
                        {
                            if fit_diag() {
                                eprintln!(
                                    "fit analytic Cauchy applied-step curvature failed ({}) {failure:?}",
                                    failure.label()
                                );
                            }
                            break 'analytic None;
                        }
                        products += 1;
                        match crate::trust_region::predicted_decrease(
                            gradient,
                            cauchy_effective,
                            cauchy_product,
                        ) {
                            Some(value) if value > 0.0 => Some(value),
                            _ => None,
                        }
                    }
                } else {
                    None
                };
                let cauchy_wins = match (tr_prediction, cauchy_prediction) {
                    (Some(tr), Some(cauchy)) => cauchy > tr,
                    (None, Some(_)) => true,
                    _ => false,
                };
                let ordinary = if cauchy_wins {
                    Some(OrdinaryStep::Cauchy)
                } else if tr_prediction.is_some() {
                    Some(OrdinaryStep::TrustRegion)
                } else {
                    None
                };
                let Some(ordinary) = ordinary else {
                    let zero_step = tr_zero && tr_eligible;
                    if zero_step
                        && let Some(outcome) =
                            stationary_outcome(problem, params, pass, options, model, cert_warm)
                    {
                        return outcome;
                    }
                    analytic_retryable = !zero_step;
                    break 'analytic None;
                };
                let ordinary_params = match ordinary {
                    OrdinaryStep::TrustRegion => &*trial_params,
                    OrdinaryStep::Cauchy => &*cauchy_params,
                };
                let Some((candidate, trial_cost)) = evaluate_trial(
                    stage_problem,
                    problem,
                    stage,
                    ordinary_params,
                    blocks,
                    penalties,
                    lambdas,
                    options,
                    evaluations,
                    sample_evaluations,
                    samples_per_pass,
                ) else {
                    return FinalOutcome::Budget;
                };
                let selected: AppliedStep = ordinary.into();
                let (prediction, metric_norm) = match selected {
                    AppliedStep::TrustRegion => {
                        (tr_prediction.unwrap_or(f64::NAN), solution.metric_norm)
                    }
                    AppliedStep::Cauchy => (
                        cauchy_prediction.unwrap_or(f64::NAN),
                        cauchy_metric_norm.unwrap_or(f64::NAN),
                    ),
                    AppliedStep::Positive => {
                        unreachable!("the analytic model selects no positive step")
                    }
                };
                if let Some(diagnostics) = analytic_diagnostics.as_mut() {
                    diagnostics.iterations = solution.iterations + products;
                }
                Some(AttemptCandidate {
                    step: selected,
                    cost: trial_cost,
                    feasible: !candidate.infeasible,
                    prediction,
                    metric_norm,
                    diagnostics: analytic_diagnostics,
                    candidate,
                })
            };
            if analytic.is_none() && !analytic_retryable {
                analytic_exhausted = true;
                recorded_analytic_diagnostics = analytic_diagnostics;
            }
        }

        let mut positive_retryable = false;
        let mut positive = match positive_attempt(
            model,
            layout,
            params,
            gradient,
            diagonal,
            positive_radius,
            tolerance,
            positive_work_limit(),
            mask,
            residual_active,
            stage_index,
            sweep_index,
            attempt,
            &preconditioner,
            coordinates,
            positive_solver,
            positive_effective,
            positive_product,
            positive_trial,
            coupled,
        ) {
            PositiveAttempt::Step(step) => {
                let positive_params = positive_trial
                    .as_ref()
                    .expect("a positive step leaves its trial");
                let Some((candidate, cost)) = evaluate_trial(
                    stage_problem,
                    problem,
                    stage,
                    positive_params,
                    blocks,
                    penalties,
                    lambdas,
                    options,
                    evaluations,
                    sample_evaluations,
                    samples_per_pass,
                ) else {
                    return FinalOutcome::Budget;
                };
                Some(AttemptCandidate {
                    step: AppliedStep::Positive,
                    cost,
                    feasible: !candidate.infeasible,
                    prediction: step.prediction,
                    metric_norm: step.metric_norm,
                    diagnostics: Some(step.diagnostics),
                    candidate,
                })
            }
            PositiveAttempt::Retryable => {
                positive_retryable = true;
                None
            }
            PositiveAttempt::Fatal => None,
        };

        if analytic.is_none() && positive.is_none() {
            if !analytic_retryable && !positive_retryable {
                return FinalOutcome::Stalled;
            }
            let next_analytic = (*radius).and_then(|current| current.shrink(0.25));
            let next_positive = (*positive_radius).and_then(|current| current.shrink(0.25));
            if next_analytic.is_none() && next_positive.is_none() {
                return FinalOutcome::Stalled;
            }
            if next_analytic.is_some() {
                *radius = next_analytic;
            }
            if next_positive.is_some() {
                *positive_radius = next_positive;
            }
            continue;
        }

        let analytic_present = analytic.is_some();
        let selected_label = analytic
            .as_ref()
            .map_or("none", |candidate| candidate.step.label());
        let analytic_gain = analytic
            .as_ref()
            .map(|candidate| realized_ratio(cost, candidate.cost, candidate.prediction));
        let positive_gain = positive
            .as_ref()
            .map(|candidate| realized_ratio(cost, candidate.cost, candidate.prediction));
        let next_radius = adapt_trust_radius(
            *radius,
            &mut memory.analytic,
            analytic.as_ref().map(|candidate| candidate.evidence(cost)),
        );
        let next_positive_radius = adapt_trust_radius(
            *positive_radius,
            &mut memory.positive,
            positive.as_ref().map(|candidate| candidate.evidence(cost)),
        );
        let analytic_realized = analytic.as_ref().map(|candidate| RealizedCandidate {
            step: candidate.step,
            cost: candidate.cost,
            feasible: candidate.feasible,
        });
        let positive_realized = positive.as_ref().map(|candidate| RealizedCandidate {
            step: candidate.step,
            cost: candidate.cost,
            feasible: candidate.feasible,
        });
        let applied = objective_pick(cost, analytic_realized, positive_realized)
            .expect("one model produced a candidate");
        for candidate in [analytic.as_ref(), positive.as_ref()].into_iter().flatten() {
            if let Err(error) = endpoint::record_proposal(
                stage_index,
                sweep_index,
                attempt,
                candidate.step.label(),
                candidate.step == applied,
                candidate.cost,
                candidate.prediction,
                candidate.metric_norm,
                candidate.feasible,
                candidate_passes(
                    cost,
                    candidate.cost,
                    candidate.prediction,
                    candidate.feasible,
                ),
                candidate
                    .diagnostics
                    .map(|diagnostics| diagnostics.iterations),
            ) {
                return FinalOutcome::Endpoint(error);
            }
        }
        #[cfg(test)]
        record_attempt(AttemptTrace {
            cost,
            applied,
            analytic: analytic.as_ref().map(|candidate| RealizedTrace {
                step: candidate.step,
                cost: candidate.cost,
                feasible: candidate.feasible,
                prediction: candidate.prediction,
                evidence: candidate.evidence(cost),
            }),
            positive: positive.as_ref().map(|candidate| RealizedTrace {
                step: candidate.step,
                cost: candidate.cost,
                feasible: candidate.feasible,
                prediction: candidate.prediction,
                evidence: candidate.evidence(cost),
            }),
        });
        let applied_radius = match applied {
            AppliedStep::Positive => {
                positive_current_radius.map_or(f64::NAN, |radius| radius.get())
            }
            _ => current_radius.get(),
        };
        let (applied_candidate, applied_params) = match applied {
            AppliedStep::Positive => (
                positive.take().expect("positive candidate"),
                positive_trial.as_mut().expect("positive trial"),
            ),
            AppliedStep::TrustRegion => (
                analytic.take().expect("analytic candidate"),
                &mut *trial_params,
            ),
            AppliedStep::Cauchy => (
                analytic.take().expect("analytic candidate"),
                &mut *cauchy_params,
            ),
        };
        let ratio = realized_ratio(cost, applied_candidate.cost, applied_candidate.prediction);
        *radius = next_radius;
        *positive_radius = next_positive_radius;
        let passes = candidate_passes(
            cost,
            applied_candidate.cost,
            applied_candidate.prediction,
            applied_candidate.feasible,
        );
        *trace = StepTrace {
            applied: Some(applied),
            ratio,
            metric_norm: applied_candidate.metric_norm,
            feasible: applied_candidate.feasible,
            rejected: trace.rejected + usize::from(!passes),
        };
        if passes {
            if fit_diag() {
                let applied_step = match applied {
                    AppliedStep::Positive => &positive_effective[..],
                    AppliedStep::TrustRegion => &effective[..],
                    AppliedStep::Cauchy => &cauchy_effective[..],
                };
                let applied_product = match applied {
                    AppliedStep::Positive => &positive_product[..],
                    AppliedStep::TrustRegion => &product[..],
                    AppliedStep::Cauchy => &cauchy_product[..],
                };
                let residual_norm = gradient
                    .iter()
                    .zip(applied_product.iter())
                    .fold(0.0, |norm, (gradient, product)| {
                        libm::hypot(norm, gradient + product)
                    });
                let relative = residual_norm / norm;
                let (worst, step_max) = applied_step.iter().enumerate().fold(
                    (0, 0.0_f64),
                    |(worst, largest), (index, value)| {
                        if value.abs() > largest {
                            (index, value.abs())
                        } else {
                            (worst, largest)
                        }
                    },
                );
                let solver_slots = match applied {
                    AppliedStep::Positive => match applied_candidate.diagnostics {
                        Some(diagnostics) => format!(
                            "solver positive termination {} proposal_residual {:.17e} selected positive ",
                            diagnostics.termination, diagnostics.relative_residual,
                        ),
                        None => String::new(),
                    },
                    _ => match analytic_diagnostics {
                        Some(diagnostics) => format!(
                            "solver analytic-tr termination {} proposal_residual {:.17e} selected {selected_label} ",
                            diagnostics.termination, diagnostics.relative_residual,
                        ),
                        None => String::new(),
                    },
                };
                let analytic_slots = if applied == AppliedStep::Positive && analytic_present {
                    match analytic_diagnostics {
                        Some(diagnostics) => format!(
                            "analytic_termination {} analytic_residual {:.17e} ",
                            diagnostics.termination, diagnostics.relative_residual
                        ),
                        None => String::new(),
                    }
                } else {
                    String::new()
                };
                eprintln!(
                    "fit stage {stage_index} sweep {sweep_index} accepted trial {:.17e} ratio {ratio:.17e} prediction {:.17e} step {step_max:.17e} at {worst} radius {applied_radius:.17e} next_radius {:.17e} iterations {} residual {relative:.17e} tolerance {tolerance:.17e} stalled 0 failure none dim {} residual_coords {} history {history} {solver_slots}{analytic_slots}applied {} analytic_gain {:.17e} positive_gain {:.17e} analytic_radius {:.17e} positive_radius {:.17e} gradient_reference {reference:.17e}",
                    applied_candidate.cost,
                    applied_candidate.prediction,
                    match applied {
                        AppliedStep::Positive => {
                            next_positive_radius.map_or(f64::NAN, |radius| radius.get())
                        }
                        _ => next_radius.map_or(f64::NAN, |radius| radius.get()),
                    },
                    applied_candidate
                        .diagnostics
                        .map_or(0, |diagnostics| diagnostics.iterations),
                    model.dim,
                    model.residual_count,
                    applied.label(),
                    analytic_gain.unwrap_or(f64::NAN),
                    positive_gain.unwrap_or(f64::NAN),
                    next_radius.map_or(f64::NAN, |radius| radius.get()),
                    next_positive_radius.map_or(f64::NAN, |radius| radius.get()),
                );
            }
            core::mem::swap(params, applied_params);
            return FinalOutcome::Accepted(Box::new(applied_candidate.candidate));
        }
        if applied_candidate.feasible
            && applied_candidate.cost.is_finite()
            && accepted(cost, applied_candidate.cost)
            && let Some(outcome) =
                stationary_outcome(problem, params, pass, options, model, cert_warm)
        {
            return outcome;
        }
        if fit_diag() {
            eprintln!(
                "fit stage {stage_index} sweep {sweep_index} rejected trial {:.17e} current {cost:.17e} ratio {ratio:.17e} prediction {:.17e} radius {applied_radius:.17e} attempt {attempt} selected {selected_label} applied {} analytic_gain {:.17e} positive_gain {:.17e} gradient_reference {reference:.17e}",
                applied_candidate.cost,
                applied_candidate.prediction,
                applied.label(),
                analytic_gain.unwrap_or(f64::NAN),
                positive_gain.unwrap_or(f64::NAN),
            );
        }
    }
    FinalOutcome::Stalled
}

/// One component joint trust-region attempt.
#[derive(Debug)]
pub(crate) enum ComponentStepOutcome {
    Accepted {
        theta: Vec<f64>,
        step: &'static str,
        iterations: usize,
    },
    Stationary(StationarityReport),
    Stalled(NoProposalReason),
    Budget,
    Endpoint(FitError),
}

impl ComponentStepOutcome {
    pub(crate) fn no_proposal(
        &self,
        component: usize,
        sweep: usize,
        evaluated_trials: usize,
    ) -> Option<JointNoProposal> {
        match self {
            Self::Stalled(reason) if evaluated_trials == 0 => Some(JointNoProposal {
                component,
                sweep,
                reason: *reason,
            }),
            _ => None,
        }
    }
}

struct StepCandidate {
    step: AppliedStep,
    cost: f64,
    feasible: bool,
    prediction: f64,
    metric_norm: f64,
    iterations: usize,
}

impl StepCandidate {
    fn evidence(&self, cost: f64) -> RadiusEvidence {
        RadiusEvidence {
            ratio: realized_ratio(cost, self.cost, self.prediction),
            metric_norm: self.metric_norm,
            acceptable: candidate_passes(cost, self.cost, self.prediction, self.feasible),
        }
    }
}

/// One joint step on a component linearization. The analytic and positive models,
/// the Cauchy candidate and their ranking are the same ones the single-body final stage
/// uses. `bounds` holds each joint coordinate's box bound: both models take the
/// [`crate::trust_region::solve_bounded`] step and the Cauchy step is projected onto the box.
/// `full` applies the exact analytic curvature and `evaluate` returns the penalized component
/// cost and feasibility at a candidate.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
pub(crate) fn component_attempts(
    model: &JointModel<'_>,
    theta: &[f64],
    bounds: &[Option<crate::layout::Bound>],
    component: usize,
    sweep: usize,
    cost: f64,
    radius: &mut Option<crate::TrustRadius>,
    positive_radius: &mut Option<crate::TrustRadius>,
    memory: &mut StepMemory,
    gradient_scale: &mut Option<f64>,
    cert_warm: &mut Option<Vec<f64>>,
    evaluations: &mut usize,
    remaining: &mut f64,
    samples_per_pass: usize,
    sweep_budget: f64,
    // Undamped factorization of `model`, shared with the caller's certificate.
    preconditioner: Option<&JointSolve>,
    evaluate: &mut dyn FnMut(&[f64]) -> Option<(f64, bool)>,
    full: &mut dyn FnMut(&[f64], &mut [f64]) -> bool,
) -> ComponentStepOutcome {
    use crate::trust_region::{TrustRegionError, TrustRegionTermination};

    let dim = model.dim;
    if theta.len() != dim || bounds.len() != dim {
        return ComponentStepOutcome::Stalled(NoProposalReason::DimensionMismatch);
    }
    let gradient: Vec<f64> = model.rhs.iter().map(|value| -*value).collect();
    let coordinates = crate::trust_region::BoxedCoordinates {
        values: theta,
        bounds,
    };
    let project = |step: &mut [f64]| {
        for ((delta, value), bound) in step.iter_mut().zip(theta).zip(bounds) {
            if let Some(bound) = bound {
                *delta = bound.project(value + *delta) - value;
            }
        }
    };
    let mut diagonal = vec![0.0_f64; dim];
    for index in 0..dim {
        let value = model.fixed[index] + model.penalty_diagonal[index] + model.data_diagonal[index];
        if !(value.is_finite() && value > 0.0) {
            return ComponentStepOutcome::Stalled(NoProposalReason::InvalidDiagonal);
        }
        diagonal[index] = value;
    }
    let norm = model
        .rhs
        .iter()
        .fold(0.0, |norm, value| libm::hypot(norm, *value));
    let certificate = |warm: &mut Option<Vec<f64>>| {
        let solve = preconditioner?;
        let report = certified_bound(model, solve, warm, CertificateOrigin::FinalStage);
        Some(report)
    };
    let stationary = |warm: &mut Option<Vec<f64>>, reason| {
        certificate(warm)
            .filter(|report| report.certificate.is_certified_stationary())
            .map_or(
                ComponentStepOutcome::Stalled(reason),
                ComponentStepOutcome::Stationary,
            )
    };
    if norm == 0.0 {
        return stationary(cert_warm, NoProposalReason::ZeroGradientUncertified);
    }
    let reference = *gradient_scale.get_or_insert(norm.max(1e-300));
    let tolerance = (0.02 * norm / reference).clamp(1e-3, 0.02);
    let Some(preconditioner) = preconditioner else {
        return ComponentStepOutcome::Stalled(NoProposalReason::FactorizationUnavailable);
    };
    let mut coupled = CoupledScratch::new(model);
    // `P M⁻¹ P g`, with `P` zeroing every coordinate on a bound: `M⁻¹` can push one outward
    // even when `g` does not, and projecting that component away can leave no model decrease.
    let held: Vec<bool> = theta
        .iter()
        .zip(bounds)
        .map(|(value, bound)| {
            bound.is_some_and(|bound| *value <= bound.lower || *value >= bound.upper)
        })
        .collect();
    let free_gradient: Vec<f64> = gradient
        .iter()
        .zip(&held)
        .map(|(slope, held)| if *held { 0.0 } else { *slope })
        .collect();
    let mut preconditioned_gradient = vec![0.0_f64; dim];
    if preconditioner
        .precondition_coupled(
            model,
            &free_gradient,
            &mut preconditioned_gradient,
            &mut coupled,
        )
        .is_err()
    {
        return ComponentStepOutcome::Stalled(NoProposalReason::PreconditionerFailed);
    }
    for (value, held) in preconditioned_gradient.iter_mut().zip(&held) {
        if *held {
            *value = 0.0;
        }
    }
    // `‖M⁻¹g‖_M`, the length of the preconditioned Newton step.
    let initial = libm::sqrt(crate::solve::dot(&gradient, &preconditioned_gradient));
    if radius.is_none() {
        *radius = crate::TrustRadius::checked(initial.max(1.0));
    }
    if positive_radius.is_none() {
        *positive_radius = crate::TrustRadius::checked(initial.max(1.0));
    }
    let mut solver = crate::trust_region::BoundedScratch::default();
    let mut positive_solver = crate::trust_region::BoundedScratch::default();
    let mut effective = vec![0.0_f64; dim];
    let mut product = vec![0.0_f64; dim];
    let mut cauchy_effective = vec![0.0_f64; dim];
    let mut cauchy_product = vec![0.0_f64; dim];
    let mut positive_effective = vec![0.0_f64; dim];
    let mut positive_product = vec![0.0_f64; dim];
    let cauchy = if full(&preconditioned_gradient, &mut cauchy_product) {
        crate::trust_region::CauchyRay::preconditioned(
            &gradient,
            &preconditioned_gradient,
            &cauchy_product,
        )
    } else {
        None
    };
    let mut analytic_exhausted = false;
    for _attempt in 1..=12 {
        if *remaining < samples_per_pass as f64
            || *evaluations as f64 + samples_per_pass as f64 > sweep_budget
        {
            return ComponentStepOutcome::Budget;
        }
        let Some(current_radius) = *radius else {
            return ComponentStepOutcome::Stalled(NoProposalReason::RadiusUnavailable);
        };
        let positive_current_radius = *positive_radius;
        let mut analytic_retryable = false;
        let mut analytic: Option<StepCandidate> = None;
        if !analytic_exhausted {
            let solution = match crate::trust_region::solve_bounded(
                &gradient,
                &diagonal,
                current_radius,
                ANALYTIC_WORK_LIMIT,
                tolerance,
                coordinates,
                |direction, out| {
                    if full(direction, out) {
                        model.project_exposure(out);
                        Ok::<(), ()>(())
                    } else {
                        Err(())
                    }
                },
                |residual, out| {
                    preconditioner.precondition_coupled(model, residual, out, &mut coupled)
                },
                &mut solver,
            ) {
                Ok(solution) => Some(solution),
                Err(failure) => {
                    analytic_retryable = matches!(
                        failure,
                        TrustRegionError::WorkLimit { .. } | TrustRegionError::Breakdown
                    );
                    None
                }
            };
            if let Some(solution) = solution {
                if solution.termination == TrustRegionTermination::ZeroGradient {
                    return stationary(cert_warm, NoProposalReason::ZeroGradientUncertified);
                }
                effective.copy_from_slice(solution.step);
                let tr_metric_norm = solution.metric_norm;
                let tr_zero = effective.iter().all(|value| *value == 0.0);
                let tr_eligible = solution.termination != TrustRegionTermination::Stationary
                    || solution.relative_residual <= tolerance;
                let tr_prediction = if tr_zero || !tr_eligible {
                    None
                } else if full(&effective, &mut product) {
                    crate::trust_region::predicted_decrease(&gradient, &effective, &product)
                        .filter(|value| *value > 0.0)
                } else {
                    None
                };
                let mut cauchy_metric_norm = None;
                let cauchy_prediction = cauchy
                    .and_then(|ray| ray.step_length(current_radius).map(|alpha| (ray, alpha)))
                    .and_then(|(ray, alpha)| {
                        for index in 0..dim {
                            cauchy_effective[index] = -alpha * preconditioned_gradient[index];
                        }
                        project(&mut cauchy_effective);
                        if full(&cauchy_effective, &mut cauchy_product) {
                            cauchy_metric_norm = Some(ray.metric_length(alpha));
                            crate::trust_region::predicted_decrease(
                                &gradient,
                                &cauchy_effective,
                                &cauchy_product,
                            )
                            .filter(|value| *value > 0.0)
                        } else {
                            None
                        }
                    });
                let cauchy_wins = match (tr_prediction, cauchy_prediction) {
                    (Some(tr), Some(cauchy)) => cauchy > tr,
                    (None, Some(_)) => true,
                    _ => false,
                };
                let ordinary = if cauchy_wins {
                    Some(OrdinaryStep::Cauchy)
                } else if tr_prediction.is_some() {
                    Some(OrdinaryStep::TrustRegion)
                } else {
                    None
                };
                if let Some(ordinary) = ordinary {
                    let ordinary_effective = match ordinary {
                        OrdinaryStep::TrustRegion => &effective,
                        OrdinaryStep::Cauchy => &cauchy_effective,
                    };
                    let ordinary_params = shifted(theta, ordinary_effective, bounds);
                    *evaluations += 1;
                    *remaining -= samples_per_pass as f64;
                    let Some((trial_cost, feasible)) = evaluate(&ordinary_params) else {
                        return ComponentStepOutcome::Budget;
                    };
                    let selected: AppliedStep = ordinary.into();
                    let (prediction, metric_norm) = match selected {
                        AppliedStep::TrustRegion => {
                            (tr_prediction.unwrap_or(f64::NAN), tr_metric_norm)
                        }
                        AppliedStep::Cauchy => (
                            cauchy_prediction.unwrap_or(f64::NAN),
                            cauchy_metric_norm.unwrap_or(f64::NAN),
                        ),
                        AppliedStep::Positive => unreachable!(),
                    };
                    analytic = Some(StepCandidate {
                        step: selected,
                        cost: trial_cost,
                        feasible,
                        iterations: solution.iterations,
                        prediction,
                        metric_norm,
                    });
                } else {
                    analytic_exhausted = true;
                }
            }
        }
        let mut positive_retryable = false;
        let mut positive: Option<StepCandidate> = None;
        if let Some(current_radius) = positive_current_radius {
            match crate::trust_region::solve_bounded(
                &gradient,
                &diagonal,
                current_radius,
                positive_work_limit(),
                tolerance,
                coordinates,
                |direction, out| {
                    model.apply_positive(direction, out);
                    Ok::<(), ()>(())
                },
                |residual, out| {
                    preconditioner.precondition_coupled(model, residual, out, &mut coupled)
                },
                &mut positive_solver,
            ) {
                Ok(solution) if solution.termination != TrustRegionTermination::ZeroGradient => {
                    positive_effective.copy_from_slice(solution.step);
                    let metric_norm = solution.metric_norm;
                    if positive_effective.iter().any(|value| *value != 0.0) {
                        model.apply_positive(&positive_effective, &mut positive_product);
                        if let Some(prediction) = crate::trust_region::predicted_decrease(
                            &gradient,
                            &positive_effective,
                            &positive_product,
                        )
                        .filter(|value| *value > 0.0)
                        {
                            *evaluations += 1;
                            *remaining -= samples_per_pass as f64;
                            let params = shifted(theta, &positive_effective, bounds);
                            if let Some((trial_cost, feasible)) = evaluate(&params) {
                                positive = Some(StepCandidate {
                                    step: AppliedStep::Positive,
                                    cost: trial_cost,
                                    feasible,
                                    iterations: solution.iterations,
                                    prediction,
                                    metric_norm,
                                });
                            } else {
                                return ComponentStepOutcome::Budget;
                            }
                        }
                    }
                }
                Err(failure) => {
                    positive_retryable = matches!(
                        failure,
                        TrustRegionError::WorkLimit { .. } | TrustRegionError::Breakdown
                    );
                }
                _ => {}
            }
        }
        if analytic.is_none() && positive.is_none() {
            if !analytic_retryable && !positive_retryable {
                return stationary(cert_warm, NoProposalReason::NoEligibleCandidate);
            }
            let next_analytic = (*radius).and_then(|current| current.shrink(0.25));
            let next_positive = (*positive_radius).and_then(|current| current.shrink(0.25));
            if next_analytic.is_none() && next_positive.is_none() {
                return ComponentStepOutcome::Stalled(NoProposalReason::RadiusExhausted);
            }
            if next_analytic.is_some() {
                *radius = next_analytic;
            }
            if next_positive.is_some() {
                *positive_radius = next_positive;
            }
            continue;
        }
        let next_radius = adapt_trust_radius(
            *radius,
            &mut memory.analytic,
            analytic.as_ref().map(|candidate| candidate.evidence(cost)),
        );
        let next_positive_radius = adapt_trust_radius(
            *positive_radius,
            &mut memory.positive,
            positive.as_ref().map(|candidate| candidate.evidence(cost)),
        );
        let analytic_realized = analytic.as_ref().map(|candidate| RealizedCandidate {
            step: candidate.step,
            cost: candidate.cost,
            feasible: candidate.feasible,
        });
        let positive_realized = positive.as_ref().map(|candidate| RealizedCandidate {
            step: candidate.step,
            cost: candidate.cost,
            feasible: candidate.feasible,
        });
        let applied = objective_pick(cost, analytic_realized, positive_realized)
            .expect("one model produced a candidate");
        for candidate in [analytic.as_ref(), positive.as_ref()].into_iter().flatten() {
            if let Err(error) = endpoint::record_proposal(
                4,
                sweep,
                component,
                candidate.step.label(),
                candidate.step == applied,
                candidate.cost,
                candidate.prediction,
                candidate.metric_norm,
                candidate.feasible,
                candidate_passes(
                    cost,
                    candidate.cost,
                    candidate.prediction,
                    candidate.feasible,
                ),
                Some(candidate.iterations),
            ) {
                return ComponentStepOutcome::Endpoint(error);
            }
        }
        *radius = next_radius;
        *positive_radius = next_positive_radius;
        let applied_candidate = match applied {
            AppliedStep::Positive => positive.take().expect("positive candidate"),
            _ => analytic.take().expect("analytic candidate"),
        };
        if candidate_passes(
            cost,
            applied_candidate.cost,
            applied_candidate.prediction,
            applied_candidate.feasible,
        ) {
            let step = match applied {
                AppliedStep::Positive => &positive_effective,
                AppliedStep::TrustRegion => &effective,
                AppliedStep::Cauchy => &cauchy_effective,
            };
            return ComponentStepOutcome::Accepted {
                theta: shifted(theta, step, bounds),
                step: applied.label(),
                iterations: applied_candidate.iterations,
            };
        }
        if applied_candidate.feasible
            && applied_candidate.cost.is_finite()
            && accepted(cost, applied_candidate.cost)
            && let Some(report) =
                certificate(cert_warm).filter(|report| report.certificate.is_certified_stationary())
        {
            return ComponentStepOutcome::Stationary(report);
        }
    }
    ComponentStepOutcome::Stalled(NoProposalReason::AttemptLimit)
}

/// `θ + step` for a feasible step; projection lands a held coordinate exactly on its bound.
fn shifted(theta: &[f64], step: &[f64], bounds: &[Option<crate::layout::Bound>]) -> Vec<f64> {
    theta
        .iter()
        .zip(step.iter())
        .zip(bounds)
        .map(|((value, step), bound)| {
            let landed = value + step;
            bound.map_or(landed, |bound| bound.project(landed))
        })
        .collect()
}

/// Residual-grid share of the model prediction for the applied residual delta.
#[cfg(all(test, feature = "synth"))]
#[allow(clippy::too_many_arguments)]
fn residual_prediction(
    layout: &Layout,
    pass: &PassOutput,
    params: &Params,
    delta: &[f64],
    lambdas: &StageLambdas,
    data_scale: f64,
) -> f64 {
    let ridge = 2.0 * lam(lambdas, BlockKind::Residual);
    let identity = identity_weight(BlockKind::Residual);
    let penalty = residual_penalty_diagonal();
    let before = &params.theta[layout.residual.clone()];
    let mut rhs = vec![0.0_f64; RESIDUAL_COEFS];
    for index in 0..RESIDUAL_COEFS {
        rhs[index] = pass.residual_gradient[index]
            - ridge * laplacian_at(before, index, &penalty)
            - identity * before[index];
    }
    let mut curvature = vec![0.0_f64; RESIDUAL_COEFS];
    let residuals = ResidualSamples::from_pass(pass);
    residual_undamped_apply(
        &residuals,
        delta,
        &mut curvature,
        &penalty,
        ridge,
        identity,
        data_scale,
    );
    crate::solve::dot(&rhs, delta) - 0.5 * crate::solve::dot(delta, &curvature)
}

/// `δ_lᵀ B_lr δ_r` over the retained rows: the GN, Student-t and barrier cross terms between
/// the joint step and the residual step, projected from the same rows.
#[cfg(all(test, feature = "synth"))]
fn residual_cross(
    rows: &[crate::problem::HessianRow],
    residual: &core::ops::Range<usize>,
    robust: bool,
    step: &[f64],
    residual_step: &[f64],
    data_scale: f64,
) -> f64 {
    let mut total = 0.0_f64;
    for row in rows {
        if row.residual_columns.is_empty() {
            continue;
        }
        let mut projected = [0.0_f64; 3];
        let mut robust_projection = 0.0_f64;
        let mut axis_projection = [0.0_f64; DOMAIN_AXES];
        for (position, (column, derivative)) in row.columns.iter().enumerate() {
            let value = step[*column as usize];
            projected[0] += derivative[0] * value;
            projected[1] += derivative[1] * value;
            projected[2] += derivative[2] * value;
            robust_projection += row.robust_terms[position] * value;
            for (axis, total) in axis_projection.iter_mut().enumerate() {
                *total += row.axis_terms[position][axis] * value;
            }
        }
        let mut residual_projected = [0.0_f64; 3];
        let mut residual_robust = 0.0_f64;
        let mut residual_axis = [0.0_f64; DOMAIN_AXES];
        for (column, derivative, robust_term, axis) in &row.residual_columns {
            let value = residual_step[*column as usize - residual.start];
            residual_projected[0] += derivative[0] * value;
            residual_projected[1] += derivative[1] * value;
            residual_projected[2] += derivative[2] * value;
            residual_robust += robust_term * value;
            for (slot, total) in residual_axis.iter_mut().enumerate() {
                *total += axis[slot] * value;
            }
        }
        total += row.weight * dot3(projected, residual_projected)
            + if robust {
                row.robust * robust_projection * residual_robust
            } else {
                0.0
            }
            + penalty_pair(&row.penalty, &axis_projection, &residual_axis);
    }
    data_scale * total
}

fn recipe_unresolved(termination: CertificateTermination) -> StationarityReport {
    StationarityReport {
        origin: CertificateOrigin::RecipeStage,
        certificate: StationarityCertificate::Unresolved { termination },
        work: None,
        bounds: None,
    }
}

fn refine_recipe(
    problem: &Problem,
    params: &mut Params,
    native_modes: &[crate::types::ExposureModeId],
    options: &FitOptions,
    lambdas: &StageLambdas,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
) -> Result<StationarityReport> {
    let local_modes: Vec<_> = problem
        .modes
        .iter()
        .enumerate()
        .filter(|(_, mode)| !native_modes.contains(mode))
        .map(|(index, _)| problem.layout.mode_of(index))
        .collect();
    let stage = &Stage {
        active: ActiveColumns {
            mode: !local_modes.is_empty(),
            ..RECIPE_STAGE.active
        },
        ..RECIPE_STAGE
    };
    let layout = &problem.layout;
    let roles = prior_roles(problem, layout);
    let split = problem.images.len() > 64;
    let mut blocks: Vec<_> = stage
        .blocks
        .iter()
        .copied()
        .filter(|kind| *kind != BlockKind::Nuisance)
        .map(|kind| make_block_with_banks(problem, kind, stage.active, HessianBanks::Joint))
        .collect();
    if split {
        for image in 0..problem.images.len() {
            blocks.push(make_image_block_with_banks(
                layout,
                image,
                stage.active,
                HessianBanks::Joint,
            ));
        }
    }
    let mut nuisance: Vec<_> = if split {
        Vec::new()
    } else {
        layout.images.clone().collect()
    };
    nuisance.extend(local_modes);
    nuisance.push(layout.clip);
    blocks.push(BlockAcc::with_banks(
        BlockKind::Nuisance,
        nuisance,
        layout.total,
        HessianBanks::Joint,
    ));
    let penalties: Vec<_> = blocks
        .iter()
        .map(|block| block_penalty(problem, block))
        .collect();
    let mut state = ConvergeState::default();
    let mut operator_rows = 0;
    let samples = problem.samples.len();
    for sweep in 0..options.max_sweeps.max(1) {
        match converge_sweep(
            layout,
            problem,
            problem,
            stage,
            options,
            params,
            &mut blocks,
            &penalties,
            lambdas,
            &roles,
            evaluations,
            sample_evaluations,
            samples,
            STAGES.len(),
            sweep,
            1e-3,
            &mut operator_rows,
            &mut state,
            SigmaPolicy::Frozen,
            InfeasiblePolicy::Report,
            "recipe ",
        )? {
            ConvergeOutcome::Stationary(mut report)
            | ConvergeOutcome::Converged(mut report)
            | ConvergeOutcome::Unresolved(mut report)
            | ConvergeOutcome::PlateauUnresolved(mut report) => {
                report.origin = CertificateOrigin::RecipeStage;
                return Ok(report);
            }
            ConvergeOutcome::Continue => {}
            ConvergeOutcome::Infeasible => {
                return Ok(recipe_unresolved(CertificateTermination::InvalidObjective));
            }
            ConvergeOutcome::Budget => {
                return Ok(recipe_unresolved(CertificateTermination::WorkLimit));
            }
            ConvergeOutcome::Stalled => break,
        }
    }
    if sample_evaluations.get() as f64 + samples as f64 > options.sweep_budget {
        return Ok(recipe_unresolved(CertificateTermination::WorkLimit));
    }
    for block in &mut blocks {
        block.reset();
    }
    let pass = problem.pass_with_rows(
        params,
        stage.active,
        &mut blocks,
        false,
        false,
        false,
        stage.intents,
        true,
        matches!(state.curvature.rows(samples), HessianRows::All),
    );
    *evaluations += 1;
    *sample_evaluations += samples;
    if pass.infeasible || !pass.cost.is_finite() {
        return Ok(recipe_unresolved(CertificateTermination::InvalidObjective));
    }
    let scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
    Ok(stationarity_bound(
        layout,
        problem,
        params,
        options,
        &blocks,
        &penalties,
        lambdas,
        &roles,
        &pass,
        scale,
        &mut state.cert_warm,
        &ResidualMask::empty(),
        CertificateOrigin::RecipeStage,
    ))
}

fn carry_params(
    native: &Problem,
    native_params: &Params,
    all: &Problem,
    positions: &[Option<usize>],
    images: &[FitImage],
) -> Params {
    let mut params = Params::initial(all.layout.clone(), all.contributors.len());
    let copy =
        |source: core::ops::Range<usize>, target: core::ops::Range<usize>, params: &mut Params| {
            params.theta[target].copy_from_slice(&native_params.theta[source]);
        };
    copy(
        native.layout.tone_beta.clone(),
        all.layout.tone_beta.clone(),
        &mut params,
    );
    params.theta[all.layout.tone_c0] = native_params.theta[native.layout.tone_c0];
    copy(
        native.layout.tint_a.clone(),
        all.layout.tint_a.clone(),
        &mut params,
    );
    copy(
        native.layout.tint_b.clone(),
        all.layout.tint_b.clone(),
        &mut params,
    );
    copy(native.layout.g.clone(), all.layout.g.clone(), &mut params);
    copy(native.layout.r.clone(), all.layout.r.clone(), &mut params);
    copy(
        native.layout.lambda.clone(),
        all.layout.lambda.clone(),
        &mut params,
    );
    copy(
        native.layout.lambda_plane.clone(),
        all.layout.lambda_plane.clone(),
        &mut params,
    );
    copy(
        native.layout.residual.clone(),
        all.layout.residual.clone(),
        &mut params,
    );
    params.theta[all.layout.clip] = native_params.theta[native.layout.clip];
    if native.parameter_ids == all.parameter_ids {
        copy(
            native.layout.response.clone(),
            all.layout.response.clone(),
            &mut params,
        );
    } else {
        let positions: std::collections::BTreeMap<_, _> = native
            .parameter_ids
            .iter()
            .enumerate()
            .map(|(index, id)| (id, index))
            .collect();
        for (index, id) in all.parameter_ids.iter().enumerate() {
            if let Some(&position) = positions.get(id) {
                params.theta[all.layout.response.start + index] =
                    native_params.theta[native.layout.response.start + position];
            }
        }
    }
    for (index, contributor) in all.contributors.iter().enumerate() {
        if let Some(position) = native
            .contributors
            .iter()
            .position(|entry| entry == contributor)
        {
            params.theta[all.layout.sigma_of(index)] =
                native_params.theta[native.layout.sigma_of(position)];
        }
    }
    for (index, mode) in all.modes.iter().enumerate() {
        if let Some(position) = native.modes.iter().position(|entry| entry == mode) {
            params.theta[all.layout.mode_of(index)] =
                native_params.theta[native.layout.mode_of(position)];
        }
    }
    let native_by_capture: std::collections::BTreeMap<_, _> = native
        .images
        .iter()
        .enumerate()
        .filter(|(_, image)| image.has_likelihood_mass())
        .filter_map(|(index, image)| image.capture_key.map(|key| (key, index)))
        .collect();
    for (index, image) in images.iter().enumerate() {
        let target = all.layout.image(index);
        let source_position = positions[index].or_else(|| {
            image
                .capture_key()
                .and_then(|key| native_by_capture.get(&key).copied())
        });
        match source_position {
            Some(position) => {
                let source = native.layout.image(position);
                params.theta[target.start..target.end]
                    .copy_from_slice(&native_params.theta[source.start..source.end]);
            }
            None => {
                params.theta[target.start] = image.exposure_hint.clamp(-8.0, 8.0);
            }
        }
    }
    params
}

fn run_frozen_responses(
    problem: &Problem,
    params: &mut Params,
    options: &FitOptions,
    lambdas: &mut StageLambdas,
    evaluations: &mut usize,
    intents: IntentFilter,
) -> Result<()> {
    let kinds = [
        BlockKind::Nuisance,
        BlockKind::ResponseTone,
        BlockKind::ResponseTint,
        BlockKind::ResponseChroma,
        BlockKind::ResponseHue,
        BlockKind::ResponseLightness,
        BlockKind::ResponseWb,
    ];
    for kind in &kinds[1..] {
        let value = lam(lambdas, *kind).max(RESPONSE_LAMBDA_FLOOR);
        set_lam(lambdas, *kind, value);
    }
    let mut blocks: Vec<BlockAcc> = kinds
        .iter()
        .map(|kind| make_block_with_banks(problem, *kind, ActiveColumns::ALL, HessianBanks::Step))
        .collect();
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(problem, block))
        .collect();
    let layout = problem.layout.clone();
    let roles = prior_roles(problem, &layout);
    let mut damping = 1e-3;
    for _ in 0..options.recipe_sweeps.max(1) {
        for block in &mut blocks {
            block.reset();
        }
        let pass = problem.pass(
            params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            intents,
        );
        *evaluations += 1;
        let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        let mut step = vec![0.0_f64; layout.total];
        solve_gauged_blocks(
            problem,
            &roles,
            params,
            options,
            &blocks,
            &penalties,
            lambdas,
            damping,
            hessian_scale,
            StepLimit::WholeStep,
            &mut step,
        );
        apply_step(params, &step);
        update_sigma(problem, params, &pass, options);
        damping = (damping * 0.3).max(1e-6);
    }
    Ok(())
}

pub(crate) fn run_responses(
    look: &looklab_model::Look,
    images: &[FitImage],
    schema: &ControlSchema,
    epoch: u32,
    base_sim: &looklab_schema::SimKey,
    model: &ControlResponseModel,
    options: &FitOptions,
) -> Result<ControlResponseFit> {
    let template = ControlResponseModel::zeroed(schema, epoch, base_sim, model.version)?;
    let mut problem = Problem::new_with(images, Some(&template), options)?;
    let layout = problem.layout.clone();
    let mut params = params_from_look(&problem, look);
    seed_response_params(&problem, &mut params, model);
    let active = ActiveColumns {
        mode: images
            .iter()
            .all(|image| image.intent == ImageIntent::Native),
        ..ActiveColumns::ALL
    };
    if !active.mode {
        for (index, mode) in problem.modes.iter().enumerate() {
            if let Some(pinned) = model.exposure.modes.get(mode.0 as usize) {
                params.theta[layout.mode_of(index)] = pinned.ev;
            }
        }
    }
    seed_exposure_gauge(&problem, &mut params, false, active.mode)?;
    let excluded = problem.screen_pinned_look(&params, options)?;
    let kinds = [
        BlockKind::Nuisance,
        BlockKind::ResponseTone,
        BlockKind::ResponseTint,
        BlockKind::ResponseChroma,
        BlockKind::ResponseHue,
        BlockKind::ResponseLightness,
        BlockKind::ResponseWb,
    ];
    let mut blocks: Vec<BlockAcc> = kinds
        .iter()
        .map(|kind| make_block_with_banks(&problem, *kind, active, HessianBanks::Step))
        .collect();
    let penalties: Vec<Vec<f64>> = blocks
        .iter()
        .map(|block| block_penalty(&problem, block))
        .collect();
    let lambdas = StageLambdas::default();
    let roles = prior_roles(&problem, &layout);
    let mut damping = 1e-3;
    for _ in 0..options.recipe_sweeps.max(1) {
        for block in &mut blocks {
            block.reset();
        }
        let pass = problem.pass(
            &params,
            active,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
        );
        let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        let mut step = vec![0.0_f64; layout.total];
        solve_gauged_blocks(
            &problem,
            &roles,
            &params,
            options,
            &blocks,
            &penalties,
            &lambdas,
            damping,
            hessian_scale,
            StepLimit::WholeStep,
            &mut step,
        );
        apply_step(&mut params, &step);
        update_sigma(&problem, &mut params, &pass, options);
        damping = (damping * 0.3).max(1e-6);
    }
    let covariance = response_uncertainty_at(&problem, &params, active, &lambdas, options)?;
    let mut result = build_control_response(
        template,
        &problem,
        &params,
        problem.parameter_ids.clone(),
        Some(covariance),
    );
    result.sample_exclusions = SampleExclusion::pinned_look_domain(excluded);
    Ok(result)
}

pub(crate) fn params_from_look(problem: &Problem, look: &looklab_model::Look) -> Params {
    let mut params = Params::initial(problem.layout.clone(), problem.contributors.len());
    apply_look(problem, &mut params, look);
    params
}

fn write_look_theta(layout: &Layout, look: &looklab_model::Look, theta: &mut [f64]) {
    let look_layout = look.layout();
    let coef = look.coef_vector();
    if let looklab_model::Tone::Spline { c0, beta } = look.tone {
        theta[layout.tone_c0] = c0;
        theta[layout.tone_beta.clone()].copy_from_slice(&beta);
    }
    theta[layout.tint_a.clone()].copy_from_slice(&coef[look_layout.tint_a.clone()]);
    theta[layout.tint_b.clone()].copy_from_slice(&coef[look_layout.tint_b.clone()]);
    theta[layout.g.clone()].copy_from_slice(&coef[look_layout.g.clone()]);
    theta[layout.r.clone()].copy_from_slice(&coef[look_layout.r.clone()]);
    theta[layout.lambda.clone()]
        .copy_from_slice(&coef[look_layout.lambda.start + S_COEFS..look_layout.lambda.end]);
    theta[layout.lambda_plane.clone()].copy_from_slice(&look.color.lambda.plane);
    theta[layout.residual.clone()].copy_from_slice(&coef[look_layout.residual.clone()]);
    theta[layout.clip] = look.clip.k;
    layout.project(theta);
}

#[cfg(all(test, feature = "synth"))]
pub(crate) fn look_theta(layout: &Layout, look: &looklab_model::Look) -> Vec<f64> {
    let mut theta = vec![0.0_f64; layout.total];
    write_look_theta(layout, look, &mut theta);
    theta
}

/// Writes `look` into `params` as it is; a free fit starts from
/// [`looklab_model::Look::with_owned_neutral_axis`].
fn apply_look(problem: &Problem, params: &mut Params, look: &looklab_model::Look) {
    write_look_theta(&problem.layout, look, &mut params.theta);
    params.layout.residual_basis = look.residual.basis;
}

pub(crate) fn seed_mode_params(
    problem: &Problem,
    params: &mut Params,
    model: &ControlResponseModel,
) {
    for (index, mode) in model.exposure.modes.iter().enumerate() {
        if let Some(position) = problem
            .modes
            .iter()
            .position(|candidate| candidate.0 as usize == index)
        {
            params.theta[problem.layout.mode_of(position)] = mode.ev;
        }
    }
}

pub(crate) fn seed_response_params(
    problem: &Problem,
    params: &mut Params,
    model: &ControlResponseModel,
) {
    for (index, id) in problem.parameter_ids.iter().enumerate() {
        params.theta[problem.layout.response.start + index] = model_value(model, id);
    }
}

/// Seeds each row group's response block from that group's model.
pub(crate) fn seed_row_responses(problem: &Problem, params: &mut Params, rows: &[RowModel<'_>]) {
    for (group, response) in problem.response_groups.iter().enumerate() {
        let Some(model) = rows
            .iter()
            .find(|row| row.group == group)
            .and_then(|row| row.model)
        else {
            continue;
        };
        for (index, id) in response.ids.iter().enumerate() {
            params.theta[problem.layout.response.start + response.start + index] =
                model_value(model, id);
        }
    }
}

pub(crate) fn model_value(model: &ControlResponseModel, id: &ResponseParamId) -> f64 {
    match id.component {
        ResponseComponent::WbR | ResponseComponent::WbB => model
            .wb
            .controls
            .iter()
            .find(|control| control.key == id.control)
            .and_then(|control| control.values.iter().find(|value| value.value == id.value))
            .map(|value| {
                if id.component == ResponseComponent::WbR {
                    value.log_gain[0]
                } else {
                    value.log_gain[1]
                }
            })
            .unwrap_or(0.0),
        _ => {
            let layer = match id.component {
                ResponseComponent::Tone => LayerKind::Tone,
                ResponseComponent::Tint => LayerKind::Tint,
                ResponseComponent::Chroma => LayerKind::Chroma,
                ResponseComponent::Hue => LayerKind::Hue,
                ResponseComponent::Lightness => LayerKind::Lightness,
                ResponseComponent::WbR | ResponseComponent::WbB => unreachable!(),
            };
            model
                .controls
                .iter()
                .find(|control| control.key == id.control)
                .and_then(|control| control.values.iter().find(|value| value.value == id.value))
                .and_then(|value| value.delta.layers.iter().find(|delta| delta.layer == layer))
                .and_then(|delta| {
                    delta
                        .entries
                        .iter()
                        .find(|(feature, _)| *feature == id.feature)
                })
                .map(|(_, value)| *value)
                .unwrap_or(0.0)
        }
    }
}

pub(crate) fn build_control_response(
    mut model: ControlResponseModel,
    problem: &Problem,
    params: &Params,
    parameter_ids: Vec<ResponseParamId>,
    covariance: Option<looklab_model::file::ResponseCovarianceEstimate>,
) -> ControlResponseFit {
    let index_of = |control: &looklab_schema::ControlKey,
                    value: &looklab_model::realization::ControlValue,
                    component: ResponseComponent,
                    feature: u32| {
        parameter_ids.iter().position(|id| {
            &id.control == control
                && &id.value == value
                && id.component == component
                && id.feature == feature
        })
    };
    let coefficient = |index: Option<usize>| match index {
        Some(index) => params.theta[problem.layout.response.start + index],
        None => 0.0,
    };
    let features: Vec<Vec<core::ops::Range<u32>>> = model
        .controls
        .iter()
        .map(|control| {
            control
                .layers()
                .into_iter()
                .map(|layer| model.fitted_features(&control.key, layer))
                .collect()
        })
        .collect();
    for (control, features) in model.controls.iter_mut().zip(&features) {
        let layers = control.layers();
        for value in &mut control.values {
            let mut delta = looklab_model::realization::Delta::default();
            for (layer, features) in layers.iter().zip(features) {
                let entries: Vec<(u32, f64)> = features
                    .clone()
                    .filter_map(|feature| {
                        let coefficient = coefficient(index_of(
                            &control.key,
                            &value.value,
                            (*layer).into(),
                            feature,
                        ));
                        (coefficient != 0.0).then_some((feature, coefficient))
                    })
                    .collect();
                if !entries.is_empty() {
                    delta.layers.push(looklab_model::realization::LayerDelta {
                        layer: *layer,
                        entries,
                    });
                }
            }
            value.delta = delta;
        }
    }
    for control in &mut model.wb.controls {
        for value in &mut control.values {
            value.log_gain = [
                coefficient(index_of(
                    &control.key,
                    &value.value,
                    ResponseComponent::WbR,
                    0,
                )),
                coefficient(index_of(
                    &control.key,
                    &value.value,
                    ResponseComponent::WbB,
                    0,
                )),
            ];
        }
    }
    for (index, mode) in model.exposure.modes.iter_mut().enumerate() {
        mode.ev = if index == 0 {
            0.0
        } else {
            problem
                .modes
                .iter()
                .position(|mode_id| mode_id.0 as usize == index)
                .map(|position| params.mode_offset(position))
                .unwrap_or(0.0)
        };
    }
    model.support = build_support(&model, problem);
    ControlResponseFit {
        model,
        parameter_ids,
        covariance,
        uncertainty_method: looklab_model::file::ProbeUncertaintyMethod::Joint,
        sample_exclusions: Vec::new(),
    }
}

fn build_support(
    model: &ControlResponseModel,
    problem: &Problem,
) -> looklab_model::realization::Support {
    use looklab_model::realization::{ControlSupport, ControlValueEvidence, EvidenceKind, Support};
    let mut controls = Vec::new();
    let native_captures: std::collections::HashSet<_> = problem
        .images
        .iter()
        .filter(|image| image.intent == ImageIntent::Native)
        .filter_map(|image| image.capture_key)
        .collect();
    let mut add = |key: &looklab_schema::ControlKey,
                   default: &looklab_model::realization::ControlValue,
                   default_observed: bool| {
        let stated: Vec<&looklab_model::realization::ControlValue> = problem
            .settings
            .iter()
            .filter_map(|settings| settings.get(key))
            .collect();
        let mut observed = Vec::new();
        if default_observed || stated.contains(&default) {
            observed.push(default.clone());
        }
        for value in stated {
            if !observed.contains(value) {
                observed.push(value.clone());
            }
        }
        let evidence = observed
            .iter()
            .map(|value| {
                let pinned = default_observed
                    || problem
                        .images
                        .iter()
                        .zip(&problem.settings)
                        .any(|(image, settings)| {
                            settings.get(key) == Some(value)
                                && (image.intent == ImageIntent::Native
                                    || image
                                        .capture_key
                                        .is_some_and(|capture| native_captures.contains(&capture)))
                        });
                ControlValueEvidence {
                    value: value.clone(),
                    kind: if pinned {
                        EvidenceKind::Pinned
                    } else {
                        EvidenceKind::RecipeOnly
                    },
                }
            })
            .collect();
        controls.push(ControlSupport {
            key: key.clone(),
            default: default.clone(),
            observed,
            evidence,
        });
    };
    for control in &model.controls {
        add(&control.key, &control.default, false);
    }
    for control in &model.wb.controls {
        add(&control.key, &control.default, false);
    }
    for step in &model.exposure.steps {
        let default = looklab_model::realization::ControlValue::Step(step.default);
        add(&step.key, &default, true);
    }
    Support { controls }
}

fn initial_params(problem: &Problem, options: &FitOptions) -> Params {
    let mut params = Params::initial(problem.layout.clone(), problem.contributors.len());
    for (index, image) in problem.images.iter().enumerate() {
        let range = params.layout.image(index);
        params.theta[range.start] = image.exposure_hint.clamp(-8.0, 8.0);
    }
    // The clip prior mean is the declared clip.
    params.theta[problem.layout.clip] = clip_coordinate(options.clip_prior.0);
    params
}

/// The standalone estimator's declared cold coordinate frame. The identity
/// Look, hinted and gauge-seeded exposures, zero free modes / WB / responses,
/// declared clip and initial sigma define which residual coordinates are free.
fn standalone_reference(problem: &Problem, options: &FitOptions) -> Result<(Params, ResidualMask)> {
    let mut params = initial_params(problem, options);
    seed_exposure_gauge(problem, &mut params, true, true)?;
    let mask = if options.fit_residual {
        uncertainty_residual_mask(problem, &params, ActiveColumns::ALL)
            .map_err(|_| FitError::EntryOutOfDomain)?
    } else {
        if !standalone_start_feasible(problem, &params) {
            return Err(FitError::EntryOutOfDomain);
        }
        ResidualMask::empty()
    };
    Ok((params, mask))
}

fn standalone_start_feasible(problem: &Problem, params: &Params) -> bool {
    let pass = problem.pass(
        params,
        ActiveColumns::ALL,
        &mut [],
        false,
        false,
        false,
        IntentFilter::NativeOnly,
    );
    !pass.infeasible && pass.cost.is_finite()
}

/// Initial guesses may be discarded, but must never replace a checked feasible
/// start with an invalid frame or a row outside the evaluator domain.
fn accept_standalone_guess(
    problem: &Problem,
    mask: &ResidualMask,
    params: &mut Params,
    guess: Params,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    label: &str,
) -> bool {
    let used = if mask.has_pinned_value(&guess.theta[problem.layout.residual.clone()])
        || !exposure_feasible(&guess, &capture_rows(problem, true, |_| true))
    {
        false
    } else {
        *evaluations += 1;
        *sample_evaluations += problem.samples.len();
        standalone_start_feasible(problem, &guess)
    };
    tracing::info!(guess = label, used, "standalone initialization");
    if fit_diag() {
        eprintln!("fit initialization {label} used {used}");
    }
    if used {
        *params = guess;
    }
    used
}

fn make_block(problem: &Problem, kind: BlockKind, active: ActiveColumns) -> BlockAcc {
    make_block_with_banks(problem, kind, active, HessianBanks::All)
}

fn make_block_with_banks(
    problem: &Problem,
    kind: BlockKind,
    active: ActiveColumns,
    banks: HessianBanks,
) -> BlockAcc {
    let layout = &problem.layout;
    let params: Vec<usize> = match kind {
        BlockKind::Tone => {
            let mut out = vec![layout.tone_c0];
            out.extend(layout.tone_beta.clone());
            out
        }
        BlockKind::Tint => {
            let mut out: Vec<usize> = layout.tint_a.clone().collect();
            out.extend(layout.tint_b.clone());
            out
        }
        BlockKind::G => layout.g.clone().collect(),
        BlockKind::R => layout.r.clone().collect(),
        BlockKind::Lambda => layout.lambda.clone().collect(),
        BlockKind::Residual => Vec::new(),
        BlockKind::Nuisance => {
            let mut out = Vec::new();
            for index in 0..problem_image_count(layout) {
                let range = layout.image(index);
                if active.image {
                    out.push(range.start);
                }
                if active.wb {
                    out.push(range.start + 1);
                    out.push(range.start + 2);
                }
            }
            if active.mode {
                out.extend(layout.modes.clone());
            }
            if active.clip {
                out.push(layout.clip);
            }
            out
        }
        BlockKind::ResponseTone
        | BlockKind::ResponseTint
        | BlockKind::ResponseChroma
        | BlockKind::ResponseHue
        | BlockKind::ResponseLightness
        | BlockKind::ResponseWb => {
            if !active.response {
                Vec::new()
            } else {
                let component = response_component(kind);
                problem
                    .parameter_ids
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| match kind {
                        BlockKind::ResponseWb => matches!(
                            id.component,
                            ResponseComponent::WbR | ResponseComponent::WbB
                        ),
                        _ => Some(id.component) == component,
                    })
                    .map(|(index, _)| layout.response.start + index)
                    .collect()
            }
        }
    };
    BlockAcc::with_banks(kind, params, layout.total, banks)
}

/// Tone block with the concatenated nuisances, for pools below the split
/// threshold where the joint conditioning is better.
fn make_joint_tone_block(problem: &Problem, active: ActiveColumns) -> BlockAcc {
    make_joint_tone_block_with_banks(problem, active, HessianBanks::All)
}

fn make_joint_tone_block_with_banks(
    problem: &Problem,
    active: ActiveColumns,
    banks: HessianBanks,
) -> BlockAcc {
    let layout = &problem.layout;
    let mut out = vec![layout.tone_c0];
    out.extend(layout.tone_beta.clone());
    for index in 0..problem_image_count(layout) {
        let range = layout.image(index);
        if active.image {
            out.push(range.start);
        }
        if active.wb {
            out.push(range.start + 1);
            out.push(range.start + 2);
        }
    }
    if active.mode {
        out.extend(layout.modes.clone());
    }
    if active.clip {
        out.push(layout.clip);
    }
    BlockAcc::with_banks(BlockKind::Tone, out, layout.total, banks)
}

/// Nuisance block for one image: exposure, `log w_R`, `log w_B`.
fn make_image_block(layout: &Layout, index: usize, active: ActiveColumns) -> BlockAcc {
    make_image_block_with_banks(layout, index, active, HessianBanks::All)
}

fn make_image_block_with_banks(
    layout: &Layout,
    index: usize,
    active: ActiveColumns,
    banks: HessianBanks,
) -> BlockAcc {
    let range = layout.image(index);
    let mut params = Vec::with_capacity(3);
    if active.image {
        params.push(range.start);
    }
    if active.wb {
        params.push(range.start + 1);
        params.push(range.start + 2);
    }
    let mut block = BlockAcc::with_banks(BlockKind::Nuisance, params, layout.total, banks);
    block.image = Some(index);
    block
}

/// Look-only blocks with the same nuisance split `stage_blocks` applies.
fn look_only_blocks(
    problem: &Problem,
    kinds: &[BlockKind],
    active: ActiveColumns,
) -> Vec<BlockAcc> {
    let split = problem.images.len() > 64;
    let mut blocks: Vec<BlockAcc> = kinds
        .iter()
        .map(|kind| {
            if *kind == BlockKind::Tone && !split {
                make_joint_tone_block(problem, active)
            } else {
                make_block(problem, *kind, active)
            }
        })
        .collect();
    if split && (active.image || active.wb) {
        for index in 0..problem.images.len() {
            blocks.push(make_image_block(&problem.layout, index, active));
        }
    }
    blocks
}

/// Mode offsets and the clip parameter.
fn make_shared_nuisance_block(
    layout: &Layout,
    active: ActiveColumns,
    banks: HessianBanks,
) -> BlockAcc {
    let mut params = Vec::new();
    if active.mode {
        params.extend(layout.modes.clone());
    }
    if active.clip {
        params.push(layout.clip);
    }
    BlockAcc::with_banks(BlockKind::Nuisance, params, layout.total, banks)
}

/// Blocks and penalties with the nuisance split applied.
#[cfg(test)]
fn stage_blocks(
    stage: &Stage,
    problem: &Problem,
    options: &FitOptions,
) -> (Vec<BlockKind>, Vec<BlockAcc>, Vec<Vec<f64>>) {
    stage_blocks_with_workspace(stage, problem, options, stage_banks(stage, options), None)
}

fn stage_banks(stage: &Stage, options: &FitOptions) -> HessianBanks {
    if stage.converge {
        HessianBanks::Joint
    } else if stage.gcv && options.run_gcv {
        HessianBanks::Gcv
    } else {
        HessianBanks::Step
    }
}

fn stage_blocks_with_workspace(
    stage: &Stage,
    problem: &Problem,
    options: &FitOptions,
    banks: HessianBanks,
    workspace: Option<&mut FoldWorkspace>,
) -> (Vec<BlockKind>, Vec<BlockAcc>, Vec<Vec<f64>>) {
    let kinds: Vec<BlockKind> = stage
        .blocks
        .iter()
        .copied()
        .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
        .collect();
    let split_nuisances = problem.images.len() > 64;
    let layout = &problem.layout;
    let mut blocks: Vec<BlockAcc> = kinds
        .iter()
        .map(|kind| {
            if *kind == BlockKind::Tone && !split_nuisances {
                make_joint_tone_block_with_banks(problem, stage.active, HessianBanks::None)
            } else {
                make_block_with_banks(problem, *kind, stage.active, HessianBanks::None)
            }
        })
        .collect();
    if split_nuisances && (stage.active.image || stage.active.wb) {
        for index in 0..problem_image_count(layout) {
            blocks.push(make_image_block_with_banks(
                layout,
                index,
                stage.active,
                HessianBanks::None,
            ));
        }
    }
    if split_nuisances && (stage.active.mode || stage.active.clip) {
        blocks.push(make_shared_nuisance_block(
            layout,
            stage.active,
            HessianBanks::None,
        ));
    }
    let mut empty = Vec::new();
    let spare = workspace.map_or(&mut empty, |workspace| &mut workspace.banks);
    for block in &mut blocks {
        block.allocate_hessians(banks, spare);
    }
    spare.clear();
    let penalties = blocks
        .iter()
        .map(|block| block_penalty(problem, block))
        .collect();
    (kinds, blocks, penalties)
}

fn is_response_kind(kind: BlockKind) -> bool {
    matches!(
        kind,
        BlockKind::ResponseTone
            | BlockKind::ResponseTint
            | BlockKind::ResponseChroma
            | BlockKind::ResponseHue
            | BlockKind::ResponseLightness
            | BlockKind::ResponseWb
    )
}
fn response_component(kind: BlockKind) -> Option<ResponseComponent> {
    match kind {
        BlockKind::ResponseTone => Some(ResponseComponent::Tone),
        BlockKind::ResponseTint => Some(ResponseComponent::Tint),
        BlockKind::ResponseChroma => Some(ResponseComponent::Chroma),
        BlockKind::ResponseHue => Some(ResponseComponent::Hue),
        BlockKind::ResponseLightness => Some(ResponseComponent::Lightness),
        _ => None,
    }
}

fn look_columns(layout: &Layout, active: ActiveColumns) -> Vec<usize> {
    let mut params = Vec::with_capacity(2300);
    params.push(layout.tone_c0);
    params.extend(layout.tone_beta.clone());
    params.extend(layout.tint_a.clone());
    params.extend(layout.tint_b.clone());
    params.extend(layout.g.clone());
    params.extend(layout.r.clone());
    params.extend(layout.lambda.clone());
    for index in 0..problem_image_count(layout) {
        let range = layout.image(index);
        if active.image {
            params.push(range.start);
        }
        if active.wb {
            params.push(range.start + 1);
            params.push(range.start + 2);
        }
    }
    if active.mode {
        params.extend(layout.modes.clone());
    }
    if active.clip {
        params.push(layout.clip);
    }
    if active.response {
        params.extend(layout.response.clone());
    }
    params
}

#[cfg(test)]
fn make_look_block(layout: &Layout, active: ActiveColumns) -> BlockAcc {
    BlockAcc::with_banks(
        BlockKind::Tone,
        look_columns(layout, active),
        layout.total,
        HessianBanks::Step,
    )
}

fn uncertainty_residual_mask(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
) -> Result<ResidualMask> {
    let mut blocks = [make_block_with_banks(
        problem,
        BlockKind::Residual,
        active,
        HessianBanks::None,
    )];
    let pass = residual_pass(
        problem,
        params,
        active,
        &mut blocks,
        false,
        false,
        false,
        IntentFilter::All,
        HessianRows::All,
    );
    if pass.infeasible || pass.residual_source.is_none() {
        return Err(FitError::UncertaintySolve);
    }
    Ok(ResidualMask::from_pass(&pass).into_owned())
}

fn joint_uncertainty_pass(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
    blocks: &mut [BlockAcc],
) -> Result<PassOutput> {
    let pass = problem.pass_with_residual_sink(
        params,
        active,
        blocks,
        false,
        true,
        false,
        IntentFilter::All,
        true,
        &mut |_, _| {},
    );
    if pass.infeasible || pass.hessian_rows != pass.active_samples {
        return Err(FitError::UncertaintySolve);
    }
    Ok(pass)
}

fn response_uncertainty_at(
    problem: &Problem,
    params: &Params,
    active: ActiveColumns,
    lambdas: &StageLambdas,
    options: &FitOptions,
) -> Result<looklab_model::file::ResponseCovarianceEstimate> {
    let layout = &problem.layout;
    let columns = look_columns(layout, active)
        .into_iter()
        .filter(|&global| global >= layout.residual.end)
        .collect();
    let mut blocks = [BlockAcc::with_banks(
        BlockKind::ResponseTone,
        columns,
        layout.total,
        HessianBanks::Uncertainty,
    )];
    let pass = joint_uncertainty_pass(problem, params, active, &mut blocks)?;
    let block = &blocks[0];
    let n = block.len();
    let mut penalty = vec![0.0; n * n];
    for (i, j, value) in response_penalty_entries(problem, lambdas) {
        let a = block.local[layout.response.start + i] as usize;
        let b = block.local[layout.response.start + j] as usize;
        penalty[a * n + b] = value;
    }
    Ok(uncertainty::response_covariance(
        problem,
        params,
        block,
        penalty,
        &pass.per_image_gradient,
        options,
    ))
}

fn make_joint_uncertainty_block(
    layout: &Layout,
    active: ActiveColumns,
    residual: Option<std::borrow::Cow<'_, ResidualMask>>,
) -> BlockAcc {
    let mut params = look_columns(layout, active);
    if let Some(mask) = residual {
        let at = params.len()
            - if active.response {
                layout.response.len()
            } else {
                0
            };
        params.splice(
            at..at,
            layout
                .residual
                .clone()
                .zip(mask.free())
                .filter_map(|(global, &free)| free.then_some(global)),
        );
    }
    BlockAcc::with_banks(
        BlockKind::Tone,
        params,
        layout.total,
        HessianBanks::Uncertainty,
    )
}

fn joint_uncertainty_penalty(
    problem: &Problem,
    lambdas: &StageLambdas,
    block: &BlockAcc,
    response: bool,
) -> Vec<f64> {
    let n = block.len();
    let mut penalty = double(combined_look_penalty(
        problem,
        &problem.layout,
        lambdas,
        n,
        response,
    ));
    let diagonal = residual_penalty_diagonal();
    let scale = 2.0 * lambdas.residual;
    let start = problem.layout.residual.start;
    for (offset, &degree) in diagonal.iter().enumerate() {
        let local = block.local[start + offset] as usize;
        if local >= n {
            continue;
        }
        penalty[local * n + local] += scale * degree;
        for axis in 0..3 {
            let (before, after) = neighbours(offset / 3, axis);
            for node in [before, after].into_iter().flatten() {
                let other = block.local[start + node * 3 + offset % 3] as usize;
                if other < n {
                    penalty[local * n + other] -= scale;
                }
            }
        }
    }
    penalty
}

#[cfg(all(test, feature = "long-tests"))]
pub(crate) fn probe_uncertainty_at_shared_endpoint(
    problem: &Problem,
    params: &Params,
    residual_free: &[bool],
    gauge_rows: Vec<Vec<(usize, f64)>>,
    lambdas: &StageLambdas,
    options: &FitOptions,
) -> Result<ProbeUncertainty> {
    let active = ActiveColumns {
        mode: false,
        response: false,
        ..ActiveColumns::ALL
    };
    let mask = ResidualMask {
        free: residual_free.to_vec(),
    };
    let mut blocks = [make_joint_uncertainty_block(
        &problem.layout,
        active,
        Some(std::borrow::Cow::Owned(mask)),
    )];
    let pass = joint_uncertainty_pass(problem, params, active, &mut blocks)?;
    let penalty = joint_uncertainty_penalty(problem, lambdas, &blocks[0], false);
    let density = density::build(problem, params, options.density_floor);
    uncertainty::probe_uncertainty(
        problem,
        params,
        &params.look(),
        gauge_rows,
        &mut blocks[0],
        &penalty,
        1.0,
        lambdas,
        &pass.per_image_gradient,
        &density,
        options,
        None,
        None,
        None,
    )
}

/// Block-diagonal penalty over the joint block, with each section's λ folded in.
fn combined_look_penalty(
    problem: &Problem,
    layout: &Layout,
    lambdas: &StageLambdas,
    n: usize,
    include_response: bool,
) -> Vec<f64> {
    let mut out = vec![0.0_f64; n * n];
    let tone = penalty_for(BlockKind::Tone);
    place(&mut out, n, &tone, 1 + TONE_COEFS, 0, lambdas.tone);
    let tint = penalty_for(BlockKind::Tint);
    place(&mut out, n, &tint, 24, layout.tint_a.start, lambdas.tint);
    let grl = penalty_for(BlockKind::G);
    place(
        &mut out,
        n,
        &grl,
        crate::layout::GRL_COEFS,
        layout.g.start,
        lambdas.grl,
    );
    place(
        &mut out,
        n,
        &grl,
        crate::layout::GRL_COEFS,
        layout.r.start,
        lambdas.grl,
    );
    let lambda = penalty_for(BlockKind::Lambda);
    place(
        &mut out,
        n,
        &lambda,
        crate::layout::LAMBDA_COEFS,
        layout.lambda.start,
        lambdas.grl,
    );
    if include_response && !layout.response.is_empty() {
        let response = response_penalty_all(problem, lambdas, layout.response.len());
        place(
            &mut out,
            n,
            &response,
            layout.response.len(),
            n - layout.response.len(),
            1.0,
        );
    }
    out
}

fn place(target: &mut [f64], n: usize, block: &[f64], m: usize, offset: usize, scale: f64) {
    for i in 0..m {
        for j in 0..m {
            target[(offset + i) * n + offset + j] += scale * block[i * m + j];
        }
    }
}

fn problem_image_count(layout: &Layout) -> usize {
    layout.images.len() / crate::layout::NUISANCE_PER_IMAGE
}

fn penalty_for(kind: BlockKind) -> Vec<f64> {
    match kind {
        BlockKind::Tone => {
            let n = 1 + TONE_COEFS;
            let mut s = vec![0.0_f64; n * n];
            for row in basis::second_difference(TONE_COEFS, false) {
                let indices: Vec<(usize, f64)> = row
                    .iter()
                    .enumerate()
                    .filter(|(_, value)| **value != 0.0)
                    .map(|(index, value)| (1 + index, *value))
                    .collect();
                accumulate_row(&mut s, n, &indices);
            }
            s
        }
        BlockKind::Tint => {
            let n = 24;
            let mut s = vec![0.0_f64; n * n];
            for offset in [0usize, 12] {
                for row in basis::second_difference(12, false) {
                    let indices: Vec<(usize, f64)> = row
                        .iter()
                        .enumerate()
                        .filter(|(_, value)| **value != 0.0)
                        .map(|(index, value)| (offset + index, *value))
                        .collect();
                    accumulate_row(&mut s, n, &indices);
                }
            }
            s
        }
        BlockKind::Lambda => {
            let full = penalty_for(BlockKind::G);
            let n = crate::layout::GRL_COEFS;
            let mut s = Vec::with_capacity(crate::layout::LAMBDA_COEFS.pow(2));
            for row in S_COEFS..n {
                s.extend_from_slice(&full[row * n + S_COEFS..(row + 1) * n]);
            }
            s
        }
        BlockKind::G | BlockKind::R => {
            let n = crate::layout::GRL_COEFS;
            let mut s = vec![0.0_f64; n * n];
            for row in basis::second_difference(S_COEFS, false) {
                let indices: Vec<(usize, f64)> = row
                    .iter()
                    .enumerate()
                    .filter(|(_, value)| **value != 0.0)
                    .map(|(index, value)| (index, *value))
                    .collect();
                accumulate_row(&mut s, n, &indices);
            }
            for hue_row in basis::second_difference(24, true) {
                for s_index in 0..S_COEFS {
                    for channel in 0..3 {
                        let indices: Vec<(usize, f64)> = hue_row
                            .iter()
                            .enumerate()
                            .filter(|(_, value)| **value != 0.0)
                            .map(|(hue, value)| {
                                (S_COEFS + (hue * S_COEFS + s_index) * 3 + channel, *value)
                            })
                            .collect();
                        accumulate_row(&mut s, n, &indices);
                    }
                }
            }
            for s_row in basis::second_difference(S_COEFS, false) {
                for hue in 0..24 {
                    for channel in 0..3 {
                        let indices: Vec<(usize, f64)> = s_row
                            .iter()
                            .enumerate()
                            .filter(|(_, value)| **value != 0.0)
                            .map(|(s_index, value)| {
                                (S_COEFS + (hue * S_COEFS + s_index) * 3 + channel, *value)
                            })
                            .collect();
                        accumulate_row(&mut s, n, &indices);
                    }
                }
            }
            for c_row in basis::second_difference(3, false) {
                for hue in 0..24 {
                    for s_index in 0..S_COEFS {
                        let indices: Vec<(usize, f64)> = c_row
                            .iter()
                            .enumerate()
                            .filter(|(_, value)| **value != 0.0)
                            .map(|(channel, value)| {
                                (S_COEFS + (hue * S_COEFS + s_index) * 3 + channel, *value)
                            })
                            .collect();
                        accumulate_row(&mut s, n, &indices);
                    }
                }
            }
            for term in 0..CORE_TERMS {
                for row in basis::second_difference(S_COEFS, false) {
                    let indices: Vec<(usize, f64)> = row
                        .iter()
                        .enumerate()
                        .filter(|(_, value)| **value != 0.0)
                        .map(|(s_index, value)| {
                            (S_COEFS + VOLUME_COEFS + s_index * CORE_TERMS + term, *value)
                        })
                        .collect();
                    accumulate_row(&mut s, n, &indices);
                }
            }
            s
        }
        BlockKind::Residual
        | BlockKind::Nuisance
        | BlockKind::ResponseTone
        | BlockKind::ResponseTint
        | BlockKind::ResponseChroma
        | BlockKind::ResponseHue
        | BlockKind::ResponseLightness
        | BlockKind::ResponseWb => Vec::new(),
    }
}

type ResponseGroup = (
    looklab_schema::ControlKey,
    ResponseComponent,
    Vec<(u32, i64, usize)>,
);

const RESPONSE_LAMBDA_FLOOR: f64 = 1.0;

/// Shrinkage plus second differences over adjacent steps, per control, component and feature.
fn response_penalty(
    problem: &Problem,
    params: &[usize],
    wb_only: bool,
    component: Option<ResponseComponent>,
) -> Vec<f64> {
    let n = params.len();
    let mut out = vec![0.0_f64; n * n];
    for local in 0..n {
        out[local * n + local] += 1.0;
    }
    let mut groups: Vec<ResponseGroup> = Vec::new();
    for (local, global) in params.iter().enumerate() {
        let Some(id) = problem
            .parameter_ids
            .get(*global - problem.layout.response.start)
        else {
            continue;
        };
        let is_wb = matches!(
            id.component,
            ResponseComponent::WbR | ResponseComponent::WbB
        );
        if is_wb != wb_only || component.is_some_and(|value| value != id.component) {
            continue;
        }
        let Some(offset) = offset_from_default(problem, id) else {
            continue;
        };
        match groups
            .iter_mut()
            .find(|(key, entry, _)| key == &id.control && *entry == id.component)
        {
            Some((_, _, entries)) => entries.push((id.feature, offset, local)),
            None => groups.push((
                id.control.clone(),
                id.component,
                vec![(id.feature, offset, local)],
            )),
        }
    }
    for (_, _, entries) in groups {
        let mut features: Vec<u32> = entries.iter().map(|(feature, _, _)| *feature).collect();
        features.sort_unstable();
        features.dedup();
        for feature in features {
            let mut points: Vec<(i64, Option<usize>)> = vec![(0, None)];
            points.extend(
                entries
                    .iter()
                    .filter(|(candidate, _, _)| *candidate == feature)
                    .map(|(_, offset, local)| (*offset, Some(*local))),
            );
            points.sort_by_key(|(offset, _)| *offset);
            points.dedup_by_key(|(offset, _)| *offset);
            for window in points.windows(3) {
                let mut indices = Vec::new();
                for (position, (_, local)) in window.iter().enumerate() {
                    if let Some(local) = local {
                        let weight = match position {
                            0 => 1.0,
                            1 => -2.0,
                            _ => 1.0,
                        };
                        indices.push((*local, weight));
                    }
                }
                accumulate_row(&mut out, n, &indices);
            }
        }
    }
    out
}

fn offset_from_default(problem: &Problem, id: &ResponseParamId) -> Option<i64> {
    let ControlValue::Step(step) = &id.value else {
        return None;
    };
    let (_, default) = problem
        .defaults
        .iter()
        .find(|(key, _)| key == &id.control)?;
    let ControlValue::Step(default) = default else {
        return None;
    };
    Some(step - default)
}

pub(crate) fn block_penalty(problem: &Problem, block: &BlockAcc) -> Vec<f64> {
    match block.kind {
        BlockKind::Nuisance => vec![0.0; block.len() * block.len()],
        BlockKind::ResponseTone
        | BlockKind::ResponseTint
        | BlockKind::ResponseChroma
        | BlockKind::ResponseHue
        | BlockKind::ResponseLightness
        | BlockKind::ResponseWb => {
            let component = response_component(block.kind);
            double(response_penalty(
                problem,
                &block.params,
                block.kind == BlockKind::ResponseWb,
                component,
            ))
        }
        kind => double(embed(penalty_for(kind), block.len())),
    }
}

fn response_penalty_all(problem: &Problem, lambdas: &StageLambdas, n: usize) -> Vec<f64> {
    let mut out = vec![0.0_f64; n * n];
    let all: Vec<usize> = problem.layout.response.clone().collect();
    let sections = [
        (Some(ResponseComponent::Tone), lambdas.response_tone, false),
        (Some(ResponseComponent::Tint), lambdas.response_tint, false),
        (
            Some(ResponseComponent::Chroma),
            lambdas.response_chroma,
            false,
        ),
        (Some(ResponseComponent::Hue), lambdas.response_hue, false),
        (
            Some(ResponseComponent::Lightness),
            lambdas.response_lightness,
            false,
        ),
        (None, lambdas.response_wb, true),
    ];
    for (component, lambda, wb_only) in sections {
        let params: Vec<usize> = all
            .iter()
            .copied()
            .filter(|global| {
                problem
                    .parameter_ids
                    .get(*global - problem.layout.response.start)
                    .is_some_and(|id| {
                        let is_wb = matches!(
                            id.component,
                            ResponseComponent::WbR | ResponseComponent::WbB
                        );
                        is_wb == wb_only && component.is_none_or(|value| value == id.component)
                    })
            })
            .collect();
        if params.is_empty() {
            continue;
        }
        let section = response_penalty(problem, &params, wb_only, component);
        for (a, global_a) in params.iter().enumerate() {
            for (b, global_b) in params.iter().enumerate() {
                out[(*global_a - problem.layout.response.start) * n
                    + (*global_b - problem.layout.response.start)] +=
                    lambda * section[a * params.len() + b];
            }
        }
    }
    out
}

/// Embeds a square penalty into a larger block as its leading submatrix.
fn embed(penalty: Vec<f64>, n: usize) -> Vec<f64> {
    let m = (penalty.len() as f64).sqrt() as usize;
    if m == n {
        return penalty;
    }
    let mut out = vec![0.0_f64; n * n];
    for i in 0..m {
        for j in 0..m {
            out[i * n + j] = penalty[i * m + j];
        }
    }
    out
}

/// Fixed prior precision (1/sd²) for shrinkage toward the identity look.
///
/// SDs: tone 8 J' on `c0` and on every increment `β_k`, tint 2 J'a'b', log G 0.3, hue 15°,
/// lightness 8 J', residual 0.5 ΔE (docs/02 §4.1).
pub(crate) fn identity_weight(kind: BlockKind) -> f64 {
    match kind {
        BlockKind::Tone => 1.0 / (8.0 * 8.0),
        BlockKind::Tint => 1.0 / (2.0 * 2.0),
        BlockKind::G => 1.0 / (0.3 * 0.3),
        BlockKind::R => 1.0 / (15.0 * 15.0),
        BlockKind::Lambda => 1.0 / (8.0 * 8.0),
        BlockKind::Residual => 1.0 / (0.5 * 0.5),
        _ => 0.0,
    }
}

fn kind_of(layout: &Layout, global: usize) -> Option<BlockKind> {
    if layout.tone_beta.contains(&global) || global == layout.tone_c0 {
        Some(BlockKind::Tone)
    } else if layout.tint_a.contains(&global) || layout.tint_b.contains(&global) {
        Some(BlockKind::Tint)
    } else if layout.g.contains(&global) {
        Some(BlockKind::G)
    } else if layout.r.contains(&global) {
        Some(BlockKind::R)
    } else if layout.lambda.contains(&global) {
        Some(BlockKind::Lambda)
    } else if layout.residual.contains(&global) {
        Some(BlockKind::Residual)
    } else {
        None
    }
}

fn identity_precision(layout: &Layout, global: usize) -> f64 {
    layout.identity_scale * kind_of(layout, global).map_or(0.0, identity_weight)
}

/// Identity-prior curvature matrix over a block.
pub(crate) fn identity_matrix(layout: &Layout, block: &BlockAcc) -> Vec<f64> {
    let n = block.len();
    let mut out = vec![0.0_f64; n * n];
    for (local, global) in block.params.iter().enumerate() {
        out[local * n + local] = identity_precision(layout, *global);
    }
    out
}

/// `Λ_id · x` restricted to the block's coordinates.
pub(crate) fn identity_apply(layout: &Layout, block: &BlockAcc, x: &[f64]) -> Vec<f64> {
    block
        .params
        .iter()
        .map(|global| identity_precision(layout, *global) * x[*global])
        .collect()
}

/// `Λ_id · (θ - m)` restricted to the block's coordinates.
pub(crate) fn identity_gradient(layout: &Layout, block: &BlockAcc, theta: &[f64]) -> Vec<f64> {
    block
        .params
        .iter()
        .map(|global| {
            identity_precision(layout, *global) * (theta[*global] - layout.identity_mean(*global))
        })
        .collect()
}

/// Diagonal of the identity-prior curvature, for GCV's diagonal approximation.
pub(crate) fn identity_curvature(layout: &Layout, block: &BlockAcc) -> Vec<f64> {
    block
        .params
        .iter()
        .map(|global| identity_precision(layout, *global))
        .collect()
}

fn accumulate_row(target: &mut [f64], n: usize, indices: &[(usize, f64)]) {
    for (i, a) in indices {
        for (j, b) in indices {
            target[i * n + j] += a * b;
        }
    }
}

fn lam(lambdas: &StageLambdas, kind: BlockKind) -> f64 {
    match kind {
        BlockKind::Tone => lambdas.tone,
        BlockKind::Tint => lambdas.tint,
        BlockKind::G | BlockKind::R | BlockKind::Lambda => lambdas.grl,
        BlockKind::Residual => lambdas.residual,
        BlockKind::Nuisance => 0.0,
        BlockKind::ResponseTone => lambdas.response_tone,
        BlockKind::ResponseTint => lambdas.response_tint,
        BlockKind::ResponseChroma => lambdas.response_chroma,
        BlockKind::ResponseHue => lambdas.response_hue,
        BlockKind::ResponseLightness => lambdas.response_lightness,
        BlockKind::ResponseWb => lambdas.response_wb,
    }
}

fn block_lambda(block: &BlockAcc, lambdas: &StageLambdas) -> f64 {
    lam(lambdas, block.kind)
}

fn set_lam(lambdas: &mut StageLambdas, kind: BlockKind, value: f64) {
    match kind {
        BlockKind::Tone => lambdas.tone = value,
        BlockKind::Tint => lambdas.tint = value,
        BlockKind::G | BlockKind::R | BlockKind::Lambda => lambdas.grl = value,
        BlockKind::Residual => lambdas.residual = value,
        BlockKind::Nuisance => {}
        BlockKind::ResponseTone => lambdas.response_tone = value,
        BlockKind::ResponseTint => lambdas.response_tint = value,
        BlockKind::ResponseChroma => lambdas.response_chroma = value,
        BlockKind::ResponseHue => lambdas.response_hue = value,
        BlockKind::ResponseLightness => lambdas.response_lightness = value,
        BlockKind::ResponseWb => lambdas.response_wb = value,
    }
}

/// Energy of the fixed identity prior over a block.
pub(crate) fn identity_cost(layout: &Layout, block: &BlockAcc, theta: &[f64]) -> f64 {
    let mut value = 0.0;
    for global in &block.params {
        let delta = theta[*global] - layout.identity_mean(*global);
        value += 0.5 * delta * identity_precision(layout, *global) * delta;
    }
    value
}

pub(crate) fn penalty_value(theta: &[f64], params: &[usize], penalty: &[f64]) -> f64 {
    let n = params.len();
    let mut value = 0.0;
    // `penalty` holds 2P.
    for i in 0..n {
        let a = theta[params[i]];
        if a == 0.0 {
            continue;
        }
        let mut row = 0.0;
        for j in 0..n {
            row += penalty[i * n + j] * theta[params[j]];
        }
        value += a * row;
    }
    0.5 * value
}

fn double(mut matrix: Vec<f64>) -> Vec<f64> {
    for value in &mut matrix {
        *value *= 2.0;
    }
    matrix
}

fn prior_cost(problem: &Problem, params: &Params, options: &FitOptions) -> f64 {
    let mut cost = 0.0;
    let exposure = 1.0 / (options.exposure_prior_sd * options.exposure_prior_sd);
    let wb = 1.0 / (options.capture_wb_prior_sd.0 * options.capture_wb_prior_sd.0);
    for (index, image) in problem.images.iter().enumerate() {
        let nuisance = params.image(index);
        let delta = nuisance[0] - image.exposure_hint;
        cost += 0.5 * delta * delta * exposure;
        cost += 0.5 * nuisance[1] * nuisance[1] * wb;
        cost += 0.5 * nuisance[2] * nuisance[2] * wb;
    }
    let mode = 1.0 / (options.exposure_mode_prior_sd * options.exposure_mode_prior_sd);
    for index in 0..problem.modes.len() {
        let offset = params.mode_offset(index) - problem.nominal_mode_offsets[index].ev();
        cost += 0.5 * offset * offset * mode;
    }
    let clip = params.clip_k();
    let (mean, sd) = options.clip_prior;
    cost += 0.5 * (clip - mean) * (clip - mean) / (sd * sd);
    for index in 0..problem.contributors.len() {
        let t = libm::log(params.sigma(index).max(1e-6));
        let (a, b) = options.sigma_prior;
        cost += 2.0 * a * t + b * libm::exp(-2.0 * t);
    }
    cost
}

fn total_cost(
    problem: &Problem,
    params: &Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    options: &FitOptions,
) -> f64 {
    let mut cost = prior_cost(problem, params, options);
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Residual {
            cost += residual_cost(
                &problem.layout,
                &params.theta,
                lam(lambdas, BlockKind::Residual),
            );
            continue;
        }
        cost += block_lambda(block, lambdas)
            * penalty_value(&params.theta, &block.params, &penalties[index]);
        cost += identity_cost(&problem.layout, block, &params.theta);
    }
    cost
}

fn prior_and_reg(
    problem: &Problem,
    params: &Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    options: &FitOptions,
) -> (f64, f64) {
    let mut reg = 0.0;
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Residual {
            reg += residual_cost(
                &problem.layout,
                &params.theta,
                lam(lambdas, BlockKind::Residual),
            );
            continue;
        }
        reg += block_lambda(block, lambdas)
            * penalty_value(&params.theta, &block.params, &penalties[index]);
        reg += identity_cost(&problem.layout, block, &params.theta);
    }
    (prior_cost(problem, params, options) + reg, reg)
}

#[allow(clippy::too_many_arguments)]
fn choose_lambdas(
    stage_index: usize,
    problem: &Problem,
    params: &Params,
    pass: &PassOutput,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &mut StageLambdas,
    options: &FitOptions,
) -> Result<()> {
    // The objective is tempered by n_eff per image, so the effective observation count is
    // `3 * n_eff * n_images`, not the raw sample count (docs/02 §4.1).
    let observations = 3.0 * options.n_eff * problem.active_images.max(1) as f64;
    let hessian_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
    let roles = prior_roles(problem, &problem.layout);
    let residuals = ResidualSamples::from_pass(pass);
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Nuisance || lam(lambdas, block.kind) != 0.0 {
            continue;
        }
        if fit_diag() {
            eprintln!("fit gcv search stage {stage_index} block {:?}", block.kind);
        }
        let choice = if block.kind == BlockKind::Residual {
            let identity = identity_weight(BlockKind::Residual);
            let diagonal: Vec<f64> = residuals
                .diagonal()
                .iter()
                .map(|value| value * hessian_scale)
                .collect();
            let fixed_diagonal = vec![identity; diagonal.len()];
            let penalty_diagonal: Vec<f64> = residual_penalty_diagonal()
                .into_iter()
                .map(|v| 2.0 * v)
                .collect();
            let (residual_rhs, rss) = residual_gradient(&residuals).ok_or_else(|| {
                FitError::RowContext("residual samples unavailable for GCV".to_string())
            })?;
            let gradient: Vec<f64> = residual_rhs
                .into_iter()
                .map(|value| -value * hessian_scale)
                .collect();
            let theta = &params.theta[problem.layout.residual.clone()];
            let fixed_gradient: Vec<f64> = theta.iter().map(|value| identity * value).collect();
            select_lambda_diagonal(
                &diagonal,
                &fixed_diagonal,
                &penalty_diagonal,
                &gradient,
                &fixed_gradient,
                theta,
                (rss * hessian_scale).max(1e-12),
                observations,
            )
        } else {
            let theta0: Vec<f64> = block
                .params
                .iter()
                .map(|index| params.theta[*index])
                .collect();
            let (prior_gradient, prior_curvature) =
                prior_terms(problem, &roles, params, options, block);
            let identity = identity_curvature(&problem.layout, block);
            let fixed_curvature: Vec<f64> = identity
                .iter()
                .zip(prior_curvature.iter())
                .map(|(left, right)| left + right)
                .collect();
            let fixed_gradient: Vec<f64> = block
                .params
                .iter()
                .enumerate()
                .map(|(local, global)| {
                    prior_gradient[local]
                        + identity[local] * (theta0[local] - problem.layout.identity_mean(*global))
                })
                .collect();
            let hessian: Vec<f64> = block
                .gn_hessian
                .iter()
                .map(|value| value * hessian_scale)
                .collect();
            let gradient: Vec<f64> = block
                .hessian_gradient
                .iter()
                .map(|value| value * hessian_scale)
                .collect();
            select_lambda(
                &hessian,
                &fixed_curvature,
                &penalties[index],
                &gradient,
                &fixed_gradient,
                &theta0,
                (pass.hessian_rss * hessian_scale).max(1e-12),
                block.len(),
                observations,
                4,
                options.seed,
            )
        };
        let mut floor = 1e-12;
        let mut value = choice.lambda.max(floor);
        if matches!(
            block.kind,
            BlockKind::ResponseTone
                | BlockKind::ResponseTint
                | BlockKind::ResponseChroma
                | BlockKind::ResponseHue
                | BlockKind::ResponseLightness
                | BlockKind::ResponseWb
        ) {
            floor = RESPONSE_LAMBDA_FLOOR;
            value = value.max(floor);
        }
        set_lam(lambdas, block.kind, value);
        if fit_diag() {
            eprintln!(
                "fit gcv stage {stage_index} block {:?} choice {:.6e} used {value:.6e} floor {floor:.6e} admissible {} scale {:.6e}",
                block.kind, choice.lambda, choice.admissible, choice.scale
            );
        } else {
            tracing::info!(
                stage = stage_index,
                block = ?block.kind,
                selected = choice.lambda,
                effective = value,
                floor,
                admissible = choice.admissible,
                scale = choice.scale,
                "GCV smoothing selection"
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Exposure(usize),
    Wb(usize),
    Mode(usize),
    Clip,
    None,
}

fn prior_roles(problem: &Problem, layout: &Layout) -> Vec<Role> {
    let mut roles = vec![Role::None; layout.total];
    for index in 0..problem_image_count(layout) {
        let range = layout.image(index);
        roles[range.start] = Role::Exposure(index);
        roles[range.start + 1] = Role::Wb(index);
        roles[range.start + 2] = Role::Wb(index);
    }
    for index in 0..problem.modes.len() {
        roles[layout.mode_of(index)] = Role::Mode(index);
    }
    roles[layout.clip] = Role::Clip;
    roles
}

/// Prior gradient and curvature of the exposure, WB, mode and clip priors.
fn prior_terms(
    problem: &Problem,
    roles: &[Role],
    params: &Params,
    options: &FitOptions,
    block: &BlockAcc,
) -> (Vec<f64>, Vec<f64>) {
    let n = block.len();
    let mut gradient = vec![0.0_f64; n];
    let mut curvature = vec![0.0_f64; n];
    let exposure = 1.0 / (options.exposure_prior_sd * options.exposure_prior_sd);
    let wb = 1.0 / (options.capture_wb_prior_sd.0 * options.capture_wb_prior_sd.0);
    let mode = 1.0 / (options.exposure_mode_prior_sd * options.exposure_mode_prior_sd);
    let (mean, sd) = options.clip_prior;
    for (local, global) in block.params.iter().enumerate() {
        match roles[*global] {
            Role::Exposure(image) => {
                let hint = problem.images[image].exposure_hint;
                gradient[local] = (params.theta[*global] - hint) * exposure;
                curvature[local] = exposure;
            }
            Role::Wb(_) => {
                gradient[local] = params.theta[*global] * wb;
                curvature[local] = wb;
            }
            Role::Mode(index) => {
                gradient[local] =
                    (params.theta[*global] - problem.nominal_mode_offsets[index].ev()) * mode;
                curvature[local] = mode;
            }
            Role::Clip => {
                gradient[local] = (params.clip_k() - mean) / (sd * sd);
                curvature[local] = 1.0 / (sd * sd);
            }
            Role::None => {}
        }
    }
    (gradient, curvature)
}

#[allow(clippy::too_many_arguments)]
fn block_gradients(
    layout: &Layout,
    problem: &Problem,
    params: &Params,
    options: &FitOptions,
    block: &BlockAcc,
    penalty: &[f64],
    lambda: f64,
    roles: &[Role],
) -> Vec<f64> {
    if block.params.is_empty() {
        return Vec::new();
    }
    let (prior_gradient, _) = prior_terms(problem, roles, params, options, block);
    let identity = identity_gradient(layout, block, &params.theta);
    let n = block.len();
    (0..n)
        .map(|local| {
            let mut regularizer = 0.0_f64;
            for other in 0..n {
                regularizer += penalty[local * n + other] * params.theta[block.params[other]];
            }
            block.gradient[local] + prior_gradient[local] + identity[local] + lambda * regularizer
        })
        .collect()
}

/// Largest projected penalized-objective derivative over one block, with the parameter
/// carrying it. A coordinate held on its bound by the gradient contributes zero.
#[allow(clippy::too_many_arguments)]
fn block_gradient_peak(
    layout: &Layout,
    problem: &Problem,
    params: &Params,
    options: &FitOptions,
    block: &BlockAcc,
    penalty: &[f64],
    lambda: f64,
    roles: &[Role],
) -> (f64, Option<usize>) {
    let gradients = block_gradients(
        layout, problem, params, options, block, penalty, lambda, roles,
    );
    let mut largest = 0.0_f64;
    let mut worst = None;
    for (local, gradient) in gradients.iter().enumerate() {
        let global = block.params[local];
        if layout
            .bound(global)
            .is_some_and(|bound| bound.binds(params.theta[global], *gradient))
        {
            continue;
        }
        if gradient.abs() > largest {
            largest = gradient.abs();
            worst = Some(block.params[local]);
        }
    }
    (largest, worst)
}

/// Inputs shared by [`gradient_max`] and its block scans.
struct GradientArgs<'a> {
    layout: &'a Layout,
    problem: &'a Problem,
    params: &'a Params,
    options: &'a FitOptions,
    blocks: &'a [BlockAcc],
    penalties: &'a [Vec<f64>],
    lambdas: &'a StageLambdas,
    roles: &'a [Role],
}

/// Largest absolute derivative of the penalized objective over the active blocks.
fn gradient_max(args: GradientArgs<'_>) -> f64 {
    args.blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.kind != BlockKind::Residual && !block.params.is_empty())
        .map(|(index, block)| {
            block_gradient_peak(
                args.layout,
                args.problem,
                args.params,
                args.options,
                block,
                &args.penalties[index],
                block_lambda(block, args.lambdas),
                args.roles,
            )
            .0
        })
        .fold(0.0_f64, f64::max)
}

/// `E = ½gᵀB⁻¹g` on the joint metric, certified by `½zᵀBz + zᵀr + ½rᵀP₀⁻¹r` for `r = g − Bz` and diagonal floor `P₀`.
#[allow(clippy::too_many_arguments)]
fn stationarity_bound(
    layout: &Layout,
    problem: &Problem,
    params: &Params,
    options: &FitOptions,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    roles: &[Role],
    pass: &PassOutput,
    data_scale: f64,
    warm: &mut Option<Vec<f64>>,
    mask: &ResidualMask,
    origin: CertificateOrigin,
) -> StationarityReport {
    let report = |certificate: StationarityCertificate,
                  work: Option<CertificateWork>,
                  bounds: Option<StationarityBounds>| {
        StationarityReport {
            origin,
            certificate,
            work,
            bounds,
        }
    };
    let model = match JointModel::new_with_payload(
        layout,
        problem,
        params,
        options,
        blocks,
        penalties,
        lambdas,
        roles,
        pass,
        data_scale,
        false,
        false,
        mask,
        ToneBasis::Realized,
        ordinary_rows::CachePayload::Metric,
    ) {
        Ok(model) => model,
        Err(failure) => {
            if fit_diag() {
                eprintln!("fit certificate model failed: {}", failure.label());
            }
            return report(
                StationarityCertificate::Unresolved {
                    termination: certificate_termination(failure),
                },
                None,
                None,
            );
        }
    };
    let solve = match JointSolve::new(&model, 0.0) {
        Ok(solve) => solve,
        Err(failure) => {
            if fit_diag() {
                eprintln!("fit certificate factor failed: {}", failure.label());
            }
            return report(
                StationarityCertificate::Unresolved {
                    termination: certificate_termination(failure),
                },
                None,
                None,
            );
        }
    };
    certified_bound(&model, &solve, warm, origin)
}

/// Full stationarity interval for an already-built undamped solve of `model`.
pub(crate) fn certified_bound(
    model: &JointModel<'_>,
    solve: &JointSolve,
    warm: &mut Option<Vec<f64>>,
    origin: CertificateOrigin,
) -> StationarityReport {
    certified_bound_with_work_limit(model, solve, warm, origin, JOINT_CG_LIMIT)
}

fn certified_bound_with_work_limit(
    model: &JointModel<'_>,
    solve: &JointSolve,
    warm: &mut Option<Vec<f64>>,
    origin: CertificateOrigin,
    work_limit: usize,
) -> StationarityReport {
    let report = |certificate: StationarityCertificate,
                  work: Option<CertificateWork>,
                  bounds: Option<StationarityBounds>| {
        StationarityReport {
            origin,
            certificate,
            work,
            bounds,
        }
    };
    if !model.exposure_feasible {
        return report(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::InvalidObjective,
            },
            None,
            None,
        );
    }
    let lower_bound = if model.exposure_gauge.rows.is_empty() {
        solve.energy_lower_bound(model)
    } else {
        let mut direction = vec![0.0; model.dim];
        let mut scratch = CoupledScratch::new(model);
        if solve
            .precondition_coupled(model, &model.rhs, &mut direction, &mut scratch)
            .is_ok()
        {
            let mut curvature = vec![0.0; model.dim];
            model.apply_undamped(&direction, &mut curvature);
            let first = crate::solve::dot(&model.rhs, &direction);
            let second = crate::solve::dot(&curvature, &direction);
            if second > 0.0 {
                first * first / (2.0 * second)
            } else {
                0.0
            }
        } else {
            0.0
        }
    };
    if lower_bound.is_finite() && lower_bound > STATIONARY_DECREMENT_NATS {
        if fit_diag() {
            eprintln!(
                "fit certificate lower bound {lower_bound:.9e} nats complete true residual_coords {} joint {}",
                model.residual_count, model.dim
            );
        }
        if let Some(lower) = Nats::checked(lower_bound) {
            return report(
                StationarityCertificate::CertifiedNonstationary { lower },
                Some(CertificateWork {
                    iterations: 0,
                    relative_residual: None,
                    dim: model.dim,
                    residual_coordinates: model.residual_count,
                }),
                None,
            );
        }
    }
    let solution = if model.exposure_gauge.rows.is_empty() {
        solve.solve(model, CERTIFICATE_TOLERANCE, None, warm.as_deref())
    } else {
        solve.solve_constrained(model, CERTIFICATE_TOLERANCE, warm.as_deref(), work_limit)
    };
    let mut solution = match solution {
        Ok(solution) => solution,
        Err(failure) => {
            if fit_diag() {
                eprintln!("fit certificate solve failed: {}", failure.label());
            }
            return report(
                StationarityCertificate::Unresolved {
                    termination: certificate_termination(failure),
                },
                None,
                None,
            );
        }
    };
    *warm = solution.warm.take();
    let work = CertificateWork {
        iterations: solution.iterations,
        relative_residual: Some(solution.relative_residual),
        dim: model.dim,
        residual_coordinates: model.residual_count,
    };
    let mut quadratic = 0.0_f64;
    let mut first = 0.0_f64;
    let mut residual_correction = 0.0_f64;
    for index in 0..model.dim {
        let residual = solution.projected_residual.as_ref().map_or_else(
            || model.rhs[index] - solution.curvature[index],
            |residual| residual[index],
        );
        // `diag(λP)` is not a Loewner lower bound of `λP`; only the prior floor is.
        // A response block contributes `2λ` because its stored penalty is `2P` with `P ⪰ I`.
        let floor = model.floor[index];
        if floor <= 0.0 || !floor.is_finite() {
            if fit_diag() {
                eprintln!("fit certificate has no SPD prior floor at joint coordinate {index}");
            }
            return report(
                StationarityCertificate::Unresolved {
                    termination: CertificateTermination::NoPriorFloor,
                },
                Some(work),
                None,
            );
        }
        quadratic += solution.delta[index] * solution.curvature[index];
        first += solution.delta[index] * residual;
        residual_correction += residual * residual / floor;
    }
    let lower = (0.5 * quadratic + first).max(0.0);
    let upper = lower + 0.5 * residual_correction;
    if !(lower.is_finite() && upper.is_finite()) {
        return report(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
            Some(work),
            None,
        );
    }
    if fit_diag() {
        eprintln!(
            "fit certificate bound {upper:.9e} nats lower {lower:.9e} complete true residual_coords {} joint {}",
            model.residual_count, model.dim
        );
    }
    let certificate = if lower > STATIONARY_DECREMENT_NATS {
        match Nats::checked(lower) {
            Some(lower) => StationarityCertificate::CertifiedNonstationary { lower },
            None => StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
        }
    } else if upper <= STATIONARY_DECREMENT_NATS {
        match Nats::checked(upper) {
            Some(upper) => StationarityCertificate::CertifiedStationary { upper },
            None => StationarityCertificate::Unresolved {
                termination: CertificateTermination::Nonfinite,
            },
        }
    } else {
        StationarityCertificate::Unresolved {
            termination: solution.failure.map_or(
                CertificateTermination::BoundNotDecisive,
                certificate_termination,
            ),
        }
    };
    if fit_diag() {
        let (verdict, kind) = match certificate {
            StationarityCertificate::CertifiedStationary { .. } => ("stationary", "upper"),
            StationarityCertificate::CertifiedNonstationary { .. } => ("nonstationary", "lower"),
            StationarityCertificate::Unresolved { .. } => ("unresolved", "none"),
        };
        let termination = match certificate {
            StationarityCertificate::CertifiedStationary { .. }
            | StationarityCertificate::CertifiedNonstationary { .. } => "resolved",
            StationarityCertificate::Unresolved { termination } => termination.label(),
        };
        eprintln!(
            "fit certificate verdict {verdict} kind {kind} termination {termination} lower {lower:.9e} upper {upper:.9e} residual {:.3e} iterations {} dim {} residual_coords {} complete true",
            solution.relative_residual, solution.iterations, model.dim, model.residual_count
        );
    }
    let bounds = match (Nats::checked(lower), Nats::checked(upper)) {
        (Some(lower), Some(upper)) => Some(StationarityBounds { lower, upper }),
        _ => None,
    };
    report(certificate, Some(work), bounds)
}

/// Full upper-bound certificate for the current linearization, when it is certified stationary.
fn certified_stationary(
    model: &JointModel<'_>,
    warm: &mut Option<Vec<f64>>,
) -> Result<Option<StationarityReport>> {
    let (evaluations, sample_evaluations) = endpoint::observed_work();
    endpoint::operation_started(
        "proposal-certificate",
        None,
        None,
        evaluations,
        sample_evaluations,
        Some(warm.as_deref()),
    )?;
    let report = JointSolve::new(model, 0.0)
        .ok()
        .map(|solve| certified_bound(model, &solve, warm, CertificateOrigin::FinalStage));
    endpoint::operation_completed(
        "proposal-certificate",
        evaluations,
        sample_evaluations,
        report.as_ref(),
    )?;
    Ok(report.filter(|report| report.certificate.is_certified_stationary()))
}

#[cfg(test)]
fn undamped_decrement(mut curvature: Vec<f64>, rhs: &[f64]) -> f64 {
    let n = rhs.len();
    if !factor_in_place(&mut curvature, n) {
        return f64::INFINITY;
    }
    let mut solution = rhs.to_vec();
    solve_in_place(&curvature, n, &mut solution);
    let energy = 0.5 * rhs.iter().zip(solution).map(|(g, z)| g * z).sum::<f64>();
    if energy.is_finite() && energy >= 0.0 {
        energy
    } else {
        f64::INFINITY
    }
}

/// Above this size, final refinement starts with the scaled retained subset.
const FULL_ROW_LIMIT: usize = 8192;

/// Outer conjugate-gradient iterations between explicit-residual checks.
const JOINT_CG_CHUNK: usize = 64;

/// Hard limit on outer conjugate-gradient iterations; the stall detector ends a solve that
/// stops improving well before it.
const JOINT_CG_LIMIT: usize = 4096;

/// Relative residual the final stationarity certificate must reach.
const CERTIFICATE_TOLERANCE: f64 = 1e-10;

/// Why a joint step was not returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SolveFailure {
    /// The iteration limit or the stall detector stopped the solve.
    WorkLimit,
    /// The operator lost positive curvature.
    NonpositiveCurvature,
    /// An image or border factorization failed.
    Factorization(&'static str),
    /// Non-finite arithmetic.
    Nonfinite,
}

impl SolveFailure {
    fn label(self) -> &'static str {
        match self {
            Self::WorkLimit => "work limit",
            Self::NonpositiveCurvature => "nonpositive curvature",
            Self::Factorization("image") => "factorization (image)",
            Self::Factorization("border") => "factorization (border)",
            Self::Factorization(_) => "factorization",
            Self::Nonfinite => "nonfinite arithmetic",
        }
    }
}

fn certificate_termination(failure: SolveFailure) -> CertificateTermination {
    match failure {
        SolveFailure::WorkLimit => CertificateTermination::WorkLimit,
        SolveFailure::NonpositiveCurvature => CertificateTermination::NonpositiveCurvature,
        SolveFailure::Factorization(_) => CertificateTermination::Factorization,
        SolveFailure::Nonfinite => CertificateTermination::Nonfinite,
    }
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
fn penalty_pair(
    matrix: &[[f64; DOMAIN_AXES]; DOMAIN_AXES],
    left: &[f64; DOMAIN_AXES],
    right: &[f64; DOMAIN_AXES],
) -> f64 {
    let mut sum = 0.0;
    for (a, left) in left.iter().enumerate() {
        if *left == 0.0 {
            continue;
        }
        for (b, right) in right.iter().enumerate() {
            sum += matrix[a][b] * left * right;
        }
    }
    sum
}

/// [`penalty_pair`] over the row-major matrix stored in [`JointRowPenalty`].
fn penalty_pair_flat(matrix: &[f64], left: &[f64], right: &[f64]) -> f64 {
    let mut sum = 0.0;
    for (a, left) in left.iter().enumerate() {
        if *left == 0.0 {
            continue;
        }
        for (b, right) in right.iter().enumerate() {
            sum += matrix[a * DOMAIN_AXES + b] * left * right;
        }
    }
    sum
}

pub(crate) struct JointRow {
    pub(crate) columns: Vec<(u32, [f64; 3])>,
    /// Image slot of the row's image columns.
    pub(crate) image: Option<u32>,
    /// Residual-grid columns `(local residual index, derivative, Jᵀr, ∂axis/∂θ)`.
    pub(crate) residual_columns: Vec<(u32, [f64; 3], f64, [f64; DOMAIN_AXES])>,
    pub(crate) weight: f64,
    pub(crate) observed: crate::observation::PositiveObserved,
    /// `Jᵀr` per column.
    pub(crate) robust_terms: Vec<f64>,
    /// `−2(ν+3)/q²` times the sample weight and the data scale.
    pub(crate) robust: f64,
    /// Penalty payload: `∂axis/∂θ` per column and the exact and SPD matrices that
    /// are not structurally zero.
    pub(crate) penalty: Option<JointRowPenalty>,
    /// Prediction second-derivative payload; present only when the model carries it.
    pub(crate) second: Option<Box<JointRowSecond>>,
}

impl JointRow {
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = self.columns.capacity() * core::mem::size_of::<(u32, [f64; 3])>()
            + self.robust_terms.capacity() * core::mem::size_of::<f64>()
            + self.residual_columns.capacity()
                * core::mem::size_of::<(u32, [f64; 3], f64, [f64; DOMAIN_AXES])>();
        if let Some(penalty) = &self.penalty {
            bytes += penalty.values.capacity() * core::mem::size_of::<f64>();
        }
        if let Some(second) = &self.second {
            bytes += core::mem::size_of::<JointRowSecond>()
                + core::mem::size_of::<[f64; 81]>()
                + second.layers.capacity() * core::mem::size_of::<Option<Layer>>()
                + second.layer_weights.capacity() * core::mem::size_of::<[f64; 4]>()
                + second.layer_slopes.capacity() * core::mem::size_of::<f64>();
        }
        bytes
    }
}

/// One allocation holding the row's axis derivatives and the present penalty
/// matrices, row-major in the same order as the former `[[f64; DOMAIN_AXES]; ...]`
/// arrays. A structurally zero matrix is omitted rather than stored and scanned.
pub(crate) struct JointRowPenalty {
    values: Vec<f64>,
    exact: bool,
    gn: bool,
}

impl JointRowPenalty {
    pub(crate) const MATRIX: usize = DOMAIN_AXES * DOMAIN_AXES;

    /// Wraps flat `axes` followed by the exact and Gauss-Newton matrices selected by
    /// `exact` and `gn`.
    pub(crate) fn from_flat(values: Vec<f64>, exact: bool, gn: bool) -> Self {
        debug_assert!(values.len() >= Self::MATRIX * (exact as usize + gn as usize));
        debug_assert_eq!(
            (values.len() - Self::MATRIX * (exact as usize + gn as usize)) % DOMAIN_AXES,
            0
        );
        Self { values, exact, gn }
    }

    /// Builds a payload from arrays, omitting structurally zero matrices.
    #[cfg(test)]
    pub(crate) fn from_arrays(
        axes: &[[f64; DOMAIN_AXES]],
        exact: &[[f64; DOMAIN_AXES]; DOMAIN_AXES],
        gn: &[[f64; DOMAIN_AXES]; DOMAIN_AXES],
    ) -> Option<Self> {
        let exact_present = exact.iter().flatten().any(|value| *value != 0.0);
        let gn_present = gn.iter().flatten().any(|value| *value != 0.0);
        if !exact_present && !gn_present {
            return None;
        }
        let mut values = Vec::with_capacity(axes.len() * DOMAIN_AXES + Self::MATRIX * 2);
        for axis in axes {
            values.extend_from_slice(axis);
        }
        if exact_present {
            for row in exact {
                values.extend_from_slice(row);
            }
        }
        if gn_present {
            for row in gn {
                values.extend_from_slice(row);
            }
        }
        Some(Self::from_flat(values, exact_present, gn_present))
    }

    fn axes(&self) -> usize {
        (self.values.len() - Self::MATRIX * (self.exact as usize + self.gn as usize)) / DOMAIN_AXES
    }

    /// `∂axis/∂θ` of one retained column.
    pub(crate) fn axis(&self, position: usize) -> &[f64] {
        debug_assert!(position < self.axes());
        let start = position * DOMAIN_AXES;
        &self.values[start..start + DOMAIN_AXES]
    }

    /// `weight * P`, absent when structurally zero.
    pub(crate) fn exact(&self) -> Option<&[f64]> {
        self.exact.then(|| {
            let start = self.axes() * DOMAIN_AXES;
            &self.values[start..start + Self::MATRIX]
        })
    }

    /// `weight * P_gn`, absent when structurally zero.
    pub(crate) fn gn(&self) -> Option<&[f64]> {
        self.gn.then(|| {
            let start = self.axes() * DOMAIN_AXES + if self.exact { Self::MATRIX } else { 0 };
            &self.values[start..start + Self::MATRIX]
        })
    }
}

/// Prediction second-derivative payload of a retained joint row.
pub(crate) struct JointRowSecond {
    /// Layer value each column moves, `None` when it mixes layers.
    layers: Vec<Option<Layer>>,
    /// `∂(t, n_a, n_b)/∂θ` in the first three slots and `∂layer/∂θ` of `layers` in
    /// the fourth.
    layer_weights: Vec<[f64; 4]>,
    /// `∂²layer/∂θ²` of a tone column, `∂w_m/∂t` of a tint column, zero otherwise.
    layer_slopes: Vec<f64>,
    /// `α w r·∂p/∂l_k` for `k = 0, 1, 2`, scaled.
    motion: [f64; 3],
    /// `Σ_m w''_m a_m`, `Σ_m w''_m b_m`, `Σ_m w'_m a_m`, `Σ_m w'_m b_m`.
    tint: [f64; 4],
    /// `α w Σ_c r_c ∂²p_c/∂l_k∂l_l`, scaled by `data_scale`.
    prediction: Box<[f64; 81]>,
}

pub(crate) struct JointGroup {
    /// First outer index of the group.
    pub(crate) start: usize,
    /// Gauss-Newton data and penalty curvature plus `λ·P` over the group's coordinates,
    /// without the Student-t rank-1 term the analytic operator adds separately.
    pub(crate) matrix: Vec<f64>,
}

/// A joint linearization assembled outside the single-Look path.
pub(crate) struct JointModelParts {
    /// Per image: joint indices of exposure, `log w_R` and `log w_B`.
    pub images: Vec<Vec<usize>>,
    /// Global parameter of each joint coordinate.
    pub globals: Vec<usize>,
    /// Retained rows, columns already mapped to joint coordinates.
    pub rows: Vec<JointRow>,
    /// `-g` over the joint space, priors and penalties included.
    pub rhs: Vec<f64>,
    /// Prior curvature diagonal.
    pub fixed: Vec<f64>,
    /// Diagonal lower bound on the prior curvature.
    pub floor: Vec<f64>,
    /// `λ·P` curvature entries.
    pub penalty: Vec<(u32, u32, f64)>,
    /// `λ·P` diagonal, for the preconditioner's prior fallback.
    pub penalty_diagonal: Vec<f64>,
    /// Full-data curvature diagonal, for LM damping.
    pub data_diagonal: Vec<f64>,
    /// Preconditioner blocks over the outer coordinates.
    pub groups: Vec<JointGroup>,
    pub outer_count: usize,
    pub border_count: usize,
    pub image_width: usize,
    pub robust: bool,
    pub second: bool,
}

/// Source of joint rows for a streamed component.
///
/// The provider visits rows in their canonical realization/sample order and reports a
/// [`SolveFailure`] when its backing cache cannot supply one. Row operators turn that
/// failure into nonfinite output; Schur construction and the solve return it. Neither
/// path substitutes zero rows.
pub(crate) trait JointRowSource {
    /// Visits every row in the order the retained path would.
    fn visit(&self, visitor: &mut dyn FnMut(&JointRow)) -> Result<(), SolveFailure>;
    /// Visits only the rows assigned to `image`, in their original order.
    ///
    /// Compact residual coupling queries one image at a time; a provider must filter its
    /// own rows rather than requiring the caller to scan them all.
    fn visit_image(
        &self,
        image: u32,
        visitor: &mut dyn FnMut(&JointRow),
    ) -> Result<(), SolveFailure>;
    /// Number of rows the provider will visit.
    fn row_count(&self) -> usize;
}

/// Incremental accumulation of the row-dependent image/border Schur blocks.
///
/// This owns only the parameter-space matrices and the joint-to-image maps. Rows are
/// folded in one at a time by [`Self::push`], so a streamed producer never has to retain
/// them. [`JointModelParts::into_model`] runs the same accumulator over retained rows.
pub(crate) struct JointRowAccumulator {
    image_outer: Vec<Vec<f64>>,
    image_border: Vec<Vec<f64>>,
    image_data: Vec<Vec<f64>>,
    outer_border: Vec<f64>,
    border_data: Vec<f64>,
    joint_image: Rc<Vec<u32>>,
    joint_local: Vec<u32>,
    image_widths: Vec<usize>,
    outer_count: usize,
    border_count: usize,
    dim: usize,
    row_outer: Vec<(usize, [f64; 3], f64, usize)>,
    row_border: Vec<(usize, [f64; 3], f64, usize)>,
    row_image: Vec<(usize, [f64; 3], f64, usize)>,
    tone_group: Option<(usize, JointGroup)>,
}

impl JointRowAccumulator {
    /// Allocates the parameter-space blocks for `images` and maps their joint indices.
    pub(crate) fn new(
        images: &[Vec<usize>],
        dim: usize,
        outer_count: usize,
        border_count: usize,
    ) -> Result<Self, SolveFailure> {
        let image_total: usize = images.iter().map(Vec::len).sum();
        if outer_count + border_count + image_total != dim {
            eprintln!("into_model check failed");
            return Err(SolveFailure::Nonfinite);
        }
        let mut seen = vec![false; dim];
        for index in 0..outer_count + border_count {
            seen[index] = true;
        }
        for globals_of_image in images {
            for &joint in globals_of_image {
                if joint < outer_count + border_count || joint >= dim || seen[joint] {
                    return Err(SolveFailure::Nonfinite);
                }
                seen[joint] = true;
            }
        }
        if seen.iter().any(|value| !*value) {
            return Err(SolveFailure::Nonfinite);
        }
        let mut joint_image = vec![u32::MAX; dim];
        let mut joint_local = vec![0u32; dim];
        for (slot, globals_of_image) in images.iter().enumerate() {
            for (local, &global) in globals_of_image.iter().enumerate() {
                joint_image[global] = slot as u32;
                joint_local[global] = local as u32;
            }
        }
        let image_widths: Vec<usize> = images.iter().map(Vec::len).collect();
        let image_outer: Vec<Vec<f64>> = images
            .iter()
            .map(|globals_of_image| vec![0.0_f64; globals_of_image.len() * outer_count])
            .collect();
        let image_border: Vec<Vec<f64>> = images
            .iter()
            .map(|globals_of_image| vec![0.0_f64; globals_of_image.len() * border_count])
            .collect();
        let image_data: Vec<Vec<f64>> = images
            .iter()
            .map(|globals_of_image| vec![0.0_f64; globals_of_image.len().pow(2)])
            .collect();
        Ok(Self {
            image_outer,
            image_border,
            image_data,
            outer_border: vec![0.0_f64; outer_count * border_count],
            border_data: vec![0.0_f64; border_count * border_count],
            joint_image: Rc::new(joint_image),
            joint_local,
            image_widths,
            outer_count,
            border_count,
            dim,
            row_outer: Vec::new(),
            row_border: Vec::new(),
            row_image: Vec::new(),
            tone_group: None,
        })
    }

    /// Checks that this accumulator matches `images` and the parts' dimension split
    /// without copying the mapping metadata.
    fn validate(
        &self,
        images: &[Vec<usize>],
        dim: usize,
        outer_count: usize,
        border_count: usize,
    ) -> Result<(), SolveFailure> {
        let image_total: usize = images.iter().map(Vec::len).sum();
        if outer_count + border_count + image_total != dim
            || self.dim != dim
            || self.outer_count != outer_count
            || self.border_count != border_count
            || self.image_widths.len() != images.len()
            || self.image_data.len() != images.len()
            || self.image_outer.len() != images.len()
            || self.image_border.len() != images.len()
            || self.joint_image.len() != dim
            || self.joint_local.len() != dim
            || self.outer_border.len() != outer_count * border_count
            || self.border_data.len() != border_count * border_count
        {
            return Err(SolveFailure::Nonfinite);
        }
        let mut seen = vec![false; dim];
        for index in 0..outer_count + border_count {
            seen[index] = true;
        }
        for (slot, globals_of_image) in images.iter().enumerate() {
            let width = globals_of_image.len();
            if self.image_widths[slot] != width
                || self.image_data[slot].len() != width * width
                || self.image_outer[slot].len() != width * outer_count
                || self.image_border[slot].len() != width * border_count
            {
                return Err(SolveFailure::Nonfinite);
            }
            for (local, &joint) in globals_of_image.iter().enumerate() {
                if joint < outer_count + border_count
                    || joint >= dim
                    || seen[joint]
                    || self.joint_image[joint] != slot as u32
                    || self.joint_local[joint] != local as u32
                {
                    return Err(SolveFailure::Nonfinite);
                }
                seen[joint] = true;
            }
        }
        if seen.iter().any(|value| !*value) {
            return Err(SolveFailure::Nonfinite);
        }
        Ok(())
    }

    /// Folds one row's image, border and outer couplings into the reduced blocks.
    pub(crate) fn push(&mut self, row: &JointRow, robust: bool) {
        let Self {
            image_outer,
            image_border,
            image_data,
            outer_border,
            border_data,
            joint_image,
            joint_local,
            image_widths,
            outer_count,
            border_count,
            row_outer,
            row_border,
            row_image,
            tone_group,
            ..
        } = self;
        let outer_count = *outer_count;
        let border_count = *border_count;
        row_outer.clear();
        row_border.clear();
        row_image.clear();
        let mut slot = u32::MAX;
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            let index = *joint as usize;
            let robust_term = row.robust_terms[position];
            if index < outer_count {
                row_outer.push((index, *derivative, robust_term, position));
            } else if index < outer_count + border_count {
                row_border.push((index - outer_count, *derivative, robust_term, position));
            } else {
                slot = joint_image[index];
                row_image.push((
                    joint_local[index] as usize,
                    *derivative,
                    robust_term,
                    position,
                ));
            }
        }
        let weight = row.weight;
        let robust = if robust { row.robust } else { 0.0 };
        // These blocks are eliminated against `apply_rows`, so they must carry the row's
        // own penalty curvature. `penalty_gn` is the SPD stand-in the positive model and the
        // group preconditioner use; folding it in here would make the reduced operator
        // something other than the Schur complement of the joint metric and can leave it
        // indefinite.
        let penalty = row.penalty.as_ref();
        let pair_with = |left: &(usize, [f64; 3], f64, usize),
                         right: &(usize, [f64; 3], f64, usize),
                         matrix: Option<&[f64]>| {
            let curvature = match (matrix, penalty) {
                (Some(matrix), Some(payload)) => {
                    penalty_pair_flat(matrix, payload.axis(left.3), payload.axis(right.3))
                }
                _ => 0.0,
            };
            weight * dot3(left.1, right.1) + robust * left.2 * right.2 + curvature
        };
        let exact = penalty.and_then(JointRowPenalty::exact);
        let pair = |left, right| pair_with(left, right, exact);
        if slot != u32::MAX {
            let slot = slot as usize;
            let width = image_widths[slot];
            for left in row_image.iter() {
                for right in row_image.iter() {
                    image_data[slot][left.0 * width + right.0] += pair(left, right);
                }
                for right in row_outer.iter() {
                    image_outer[slot][left.0 * outer_count + right.0] += pair(left, right);
                }
                for right in row_border.iter() {
                    image_border[slot][left.0 * border_count + right.0] += pair(left, right);
                }
            }
        }
        for left in row_outer.iter() {
            for right in row_border.iter() {
                outer_border[left.0 * border_count + right.0] += pair(left, right);
            }
        }
        for left in row_border.iter() {
            for right in row_border.iter() {
                border_data[left.0 * border_count + right.0] += pair(left, right);
            }
        }
        if let Some((width, group)) = tone_group {
            let range = group.start..group.start + *width;
            row_outer.retain(|entry| range.contains(&entry.0));
            let gn = penalty.and_then(JointRowPenalty::gn);
            for left in row_outer.iter() {
                for right in row_outer.iter() {
                    group.matrix[(left.0 - group.start) * *width + right.0 - group.start] +=
                        pair_with(left, right, gn);
                }
            }
        }
    }
}

impl JointModelParts {
    /// Builds the reduced linearization from retained rows whose columns are joint indices.
    #[cfg(test)]
    pub(crate) fn into_model<'a>(self) -> Result<JointModel<'a>, SolveFailure> {
        let accumulator = JointRowAccumulator::new(
            &self.images,
            self.globals.len(),
            self.outer_count,
            self.border_count,
        )?;
        self.into_model_with_accumulator(accumulator)
    }

    /// Finalizes a reduced linearization after a streamed component has pushed its rows
    /// into `accumulator`.
    ///
    /// Rows still retained in [`Self::rows`] are folded in here in their original order;
    /// a streamed component leaves that vector empty.
    pub(crate) fn into_model_with_accumulator<'a>(
        self,
        mut accumulator: JointRowAccumulator,
    ) -> Result<JointModel<'a>, SolveFailure> {
        let JointModelParts {
            images,
            globals,
            rows,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            groups,
            outer_count,
            border_count,
            image_width,
            robust,
            second,
        } = self;
        let dim = globals.len();
        accumulator.validate(&images, dim, outer_count, border_count)?;
        if fixed.len() != dim
            || floor.len() != dim
            || rhs.len() != dim
            || data_diagonal.len() != dim
            || penalty_diagonal.len() != dim
            || images.iter().flatten().any(|index| *index >= dim)
            || groups.iter().any(|group| {
                group.start + (group.matrix.len() as f64).sqrt() as usize > outer_count
            })
        {
            return Err(SolveFailure::Nonfinite);
        }
        if fixed
            .iter()
            .chain(floor.iter())
            .chain(rhs.iter())
            .chain(data_diagonal.iter())
            .any(|value| !value.is_finite())
        {
            return Err(SolveFailure::Nonfinite);
        }
        for row in &rows {
            accumulator.push(row, robust);
        }
        let JointRowAccumulator {
            image_outer,
            image_border,
            image_data,
            mut outer_border,
            mut border_data,
            joint_image,
            joint_local,
            ..
        } = accumulator;
        for &(row, column, value) in &penalty {
            let row = row as usize;
            let column = column as usize;
            let row_border = row >= outer_count && row < outer_count + border_count;
            let column_border = column >= outer_count && column < outer_count + border_count;
            if row_border && column_border {
                border_data[(row - outer_count) * border_count + (column - outer_count)] += value;
            } else if row < outer_count && column_border {
                outer_border[row * border_count + (column - outer_count)] += value;
            }
        }
        let image_range: Vec<(usize, usize)> = images
            .iter()
            .map(|globals_of_image| {
                (
                    globals_of_image.first().copied().unwrap_or(0),
                    globals_of_image.len(),
                )
            })
            .collect();
        Ok(JointModel {
            images,
            globals,
            rows,
            row_source: None,
            tone_increments: ToneIncrements::default(),
            exposure_gauge: ExposureGauge::default(),
            exposure_feasible: true,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            image_outer,
            image_border,
            image_data,
            outer_border,
            border_data,
            image_range,
            joint_image,
            joint_local,
            groups,
            outer_count,
            border_count,
            residual_start: dim,
            residual_count: 0,
            residual_local_of: Vec::new(),
            residual_data_scale: 1.0,
            residuals: ResidualSamples::Slice(&[]),
            image_width,
            dim,
            robust,
            second,
        })
    }
}

pub(crate) fn capture_weights<K: Copy + Eq + std::hash::Hash>(
    groups: impl IntoIterator<Item = Option<K>>,
) -> Vec<f64> {
    let groups: Vec<_> = groups.into_iter().collect();
    let mut counts = std::collections::HashMap::new();
    for group in groups.iter().flatten() {
        *counts.entry(*group).or_insert(0usize) += 1;
    }
    groups
        .iter()
        .map(|group| group.map_or(1.0, |id| 1.0 / counts[&id] as f64))
        .collect()
}

#[derive(Default)]
pub(crate) struct ExposureGauge {
    pub(crate) rows: Vec<Vec<(usize, f64)>>,
}

impl ExposureGauge {
    pub(crate) fn new(
        rows: Vec<Vec<(usize, f64)>>,
        dim: usize,
    ) -> std::result::Result<Self, SolveFailure> {
        let mut gauge = Self::default();
        if rows.is_empty() {
            return Ok(gauge);
        }
        let mut values = vec![0.0; dim];
        for row in rows {
            values.fill(0.0);
            for (index, weight) in row {
                if index >= dim || !weight.is_finite() {
                    return Err(SolveFailure::Nonfinite);
                }
                values[index] += weight;
            }
            let norm = crate::solve::dot(&values, &values);
            gauge.project(&mut values);
            gauge.project(&mut values);
            let length = libm::sqrt(crate::solve::dot(&values, &values));
            if length > 1e-12 * libm::sqrt(norm) {
                gauge.rows.push(
                    values
                        .iter()
                        .enumerate()
                        .filter(|(_, value)| **value != 0.0)
                        .map(|(index, value)| (index, value / length))
                        .collect(),
                );
            }
        }
        Ok(gauge)
    }

    pub(crate) fn project(&self, values: &mut [f64]) {
        for row in &self.rows {
            let along = Self::dot(row, values);
            for &(index, weight) in row {
                values[index] -= along * weight;
            }
        }
    }

    fn dot(row: &[(usize, f64)], values: &[f64]) -> f64 {
        row.iter()
            .map(|&(index, weight)| weight * values[index])
            .sum()
    }
}

#[cfg_attr(feature = "replay", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct CaptureCoordinates {
    pub(crate) exposure_offsets: Vec<f64>,
    pub(crate) pins: Vec<crate::CaptureNuisance>,
}

fn capture_rows(
    problem: &Problem,
    free_look: bool,
    free_mode: impl Fn(usize) -> bool,
) -> Vec<crate::hierarchical::component::ExposureConstraint> {
    use crate::hierarchical::component::{
        CaptureAlias, CaptureBlock, CaptureObservation, capture_constraints,
    };
    let coordinates = problem.capture_coordinates.as_ref();
    let offset = |index: usize| coordinates.map_or(0.0, |c| c.exposure_offsets[index]);
    let mut captures = Vec::<CaptureBlock>::new();
    let mut observations = Vec::new();
    let mut by_key = std::collections::BTreeMap::new();
    let images = problem.images.iter().enumerate();
    for (index, image) in images
        .clone()
        .filter(|(_, image)| image.intent == ImageIntent::Native)
        .chain(images.filter(|(_, image)| image.intent != ImageIntent::Native))
    {
        if !image.has_capture_mass() {
            continue;
        }
        let slots = std::array::from_fn(|channel| problem.layout.image(index).start + channel);
        let key = image.capture_key;
        let capture = if let Some(capture) = key.and_then(|key| by_key.get(&key).copied()) {
            let first: &mut CaptureBlock = &mut captures[capture];
            first.aliases.push(CaptureAlias {
                slots,
                exposure_offset: offset(index),
            });
            capture
        } else {
            let capture = captures.len();
            let pin = coordinates.and_then(|c| {
                c.pins
                    .iter()
                    .find(|pin| key == Some(crate::types::CaptureKey::Stored(pin.id)))
                    .copied()
            });
            captures.push(CaptureBlock {
                id: pin.map(|pin| pin.id),
                slots,
                hint: image.exposure_hint - offset(index),
                pin,
                exposure_offset: offset(index),
                aliases: Vec::new(),
            });
            if let Some(key) = key {
                by_key.insert(key, capture);
            }
            capture
        };
        if image.intent == ImageIntent::Native {
            observations.push(CaptureObservation {
                capture,
                family: 0,
                body: [
                    image
                        .mode
                        .filter(|&mode| free_mode(mode))
                        .map(|mode| (0, mode as u32)),
                    None,
                    None,
                ],
            });
        }
    }
    capture_constraints(
        &observations,
        1,
        &captures,
        coordinates.is_some() || free_look || problem.family_exposure_pinned,
    )
}

pub(crate) fn exposure_rows(
    problem: &Problem,
    free_look: bool,
    free_mode: impl Fn(usize) -> bool,
) -> Vec<Vec<(usize, f64)>> {
    capture_rows(problem, free_look, free_mode)
        .into_iter()
        .map(|constraint| constraint.row)
        .collect()
}

fn exposure_feasible(
    params: &Params,
    rows: &[crate::hierarchical::component::ExposureConstraint],
) -> bool {
    rows.iter().all(|row| {
        (ExposureGauge::dot(&row.row, &params.theta) - row.target).abs() <= 1e-10 * row.total_weight
    })
}

fn seed_exposure_gauge(
    problem: &Problem,
    params: &mut Params,
    free_look: bool,
    free_modes: bool,
) -> Result<()> {
    let rows = capture_rows(problem, free_look, |_| free_modes);
    if rows
        .iter()
        .all(|row| ExposureGauge::dot(&row.row, &params.theta) == row.target)
    {
        return Ok(());
    }
    let mut gauge = ExposureGauge::default();
    let mut direction = vec![0.0; problem.layout.total];
    for row in &rows {
        direction.fill(0.0);
        for &(global, weight) in &row.row {
            direction[global] += weight;
        }
        let norm = crate::solve::dot(&direction, &direction);
        gauge.project(&mut direction);
        gauge.project(&mut direction);
        let length = libm::sqrt(crate::solve::dot(&direction, &direction));
        if length <= 1e-12 * libm::sqrt(norm) {
            continue;
        }
        let correction =
            (row.target - ExposureGauge::dot(&row.row, &params.theta)) / (length * length);
        for (value, &delta) in params.theta.iter_mut().zip(&direction) {
            *value += correction * delta;
        }
        gauge.rows.push(
            direction
                .iter()
                .enumerate()
                .filter(|(_, value)| **value != 0.0)
                .map(|(index, value)| (index, value / length))
                .collect(),
        );
    }
    if !exposure_feasible(params, &rows) {
        return Err(FitError::RowContext(
            "capture constraints are infeasible at initialization".into(),
        ));
    }
    Ok(())
}

/// Frozen final-stage linearization: full-data penalized gradient and undamped joint
/// curvature. Image blocks and the border are eliminated, so the solve runs over Look coefficients.
pub(crate) struct JointModel<'a> {
    /// Per image: global indices of exposure, `log w_R` and `log w_B`.
    pub(crate) images: Vec<Vec<usize>>,
    /// Global parameter of each joint coordinate.
    pub(crate) globals: Vec<usize>,
    /// Retained rows, columns already mapped to joint coordinates.
    pub(crate) rows: Vec<JointRow>,
    /// Streamed provider used instead of [`Self::rows`] by the row operators.
    row_source: Option<Rc<dyn JointRowSource>>,
    tone_increments: ToneIncrements,
    exposure_gauge: ExposureGauge,
    exposure_feasible: bool,
    /// `-g` over the joint space, priors and penalties included.
    pub(crate) rhs: Vec<f64>,
    /// Prior and identity curvature diagonal.
    fixed: Vec<f64>,
    /// Diagonal lower bound on the prior curvature: [`Self::fixed`] plus `2λ` for a
    /// response block, because `block_penalty` stores `2P` with `P ⪰ I`.
    floor: Vec<f64>,
    /// `λ·P` curvature entries.
    penalty: Vec<(u32, u32, f64)>,
    /// `λ·P` diagonal, for the preconditioner's prior fallback.
    penalty_diagonal: Vec<f64>,
    /// Full-data curvature diagonal, for LM damping.
    data_diagonal: Vec<f64>,
    /// Data coupling of each image block to the outer coordinates, `m × q`.
    image_outer: Vec<Vec<f64>>,
    /// Data coupling of each image block to the border, `m × k`.
    image_border: Vec<Vec<f64>>,
    /// Data curvature of each image block, `m × m`.
    image_data: Vec<Vec<f64>>,
    /// Data coupling of the outer coordinates to the border, `q × k`.
    outer_border: Vec<f64>,
    /// Data curvature of the border block, `k × k`.
    border_data: Vec<f64>,
    /// Joint range of each image block.
    image_range: Vec<(usize, usize)>,
    /// Image slot of each joint coordinate, `u32::MAX` outside image blocks.
    joint_image: Rc<Vec<u32>>,
    /// Local image index of each joint coordinate.
    joint_local: Vec<u32>,
    /// Preconditioner blocks over the outer coordinates.
    groups: Vec<JointGroup>,
    pub(crate) outer_count: usize,
    pub(crate) border_count: usize,
    /// First joint index of the compact free residual block.
    residual_start: usize,
    /// Free residual coordinates in the joint vector, zero when the block is absent.
    residual_count: usize,
    /// Compact local index of each global residual coordinate; `u32::MAX` when pinned.
    residual_local_of: Vec<u32>,
    /// Residual data curvature scale.
    residual_data_scale: f64,
    /// Linearization samples of the residual data block.
    residuals: ResidualSamples<'a>,
    /// Largest image block width, for scratch sizing.
    pub(crate) image_width: usize,
    pub(crate) dim: usize,
    /// Whether the rows carry the Student-t robust-weight correction.
    pub(crate) robust: bool,
    /// Whether the rows carry the prediction's second derivative.
    pub(crate) second: bool,
}

enum ToneBasis {
    Realized,
    #[cfg(test)]
    Raw,
}

impl<'a> JointModel<'a> {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        layout: &Layout,
        problem: &Problem,
        params: &Params,
        options: &FitOptions,
        blocks: &[BlockAcc],
        penalties: &[Vec<f64>],
        lambdas: &StageLambdas,
        roles: &[Role],
        pass: &'a PassOutput,
        data_scale: f64,
        robust: bool,
        second: bool,
        mask: &ResidualMask,
    ) -> Result<Self, SolveFailure> {
        Self::new_with_payload(
            layout,
            problem,
            params,
            options,
            blocks,
            penalties,
            lambdas,
            roles,
            pass,
            data_scale,
            robust,
            second,
            mask,
            ToneBasis::Raw,
            ordinary_rows::CachePayload::Analytic,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_payload(
        layout: &Layout,
        problem: &Problem,
        params: &Params,
        options: &FitOptions,
        blocks: &[BlockAcc],
        penalties: &[Vec<f64>],
        lambdas: &StageLambdas,
        roles: &[Role],
        pass: &'a PassOutput,
        data_scale: f64,
        robust: bool,
        second: bool,
        mask: &ResidualMask,
        tone_basis: ToneBasis,
        cache_payload: ordinary_rows::CachePayload,
    ) -> Result<Self, SolveFailure> {
        let response_tone = blocks
            .iter()
            .position(|block| block.kind == BlockKind::ResponseTone);
        let tone_increments =
            if matches!(tone_basis, ToneBasis::Realized) && response_tone.is_some() {
                ToneIncrements::new(problem)
            } else {
                ToneIncrements::default()
            };
        let mut gradients: Vec<Vec<f64>> = vec![Vec::new(); blocks.len()];
        let mut held = vec![false; layout.total];
        for (index, block) in blocks.iter().enumerate() {
            if block.kind == BlockKind::Residual {
                continue;
            }
            gradients[index] = block_gradients(
                layout,
                problem,
                params,
                options,
                block,
                &penalties[index],
                block_lambda(block, lambdas),
                roles,
            );
        }
        if !tone_increments.is_empty()
            && let Some(response) = response_tone
            && let Some(tone) = blocks
                .iter()
                .position(|block| block.kind == BlockKind::Tone)
        {
            for (index, &global) in blocks[response].params.iter().enumerate() {
                if let Some(beta) = tone_increments.beta(global) {
                    let local = blocks[tone].local[beta];
                    if local != u32::MAX {
                        let delta = gradients[response][index];
                        gradients[tone][local as usize] -= delta;
                    }
                }
            }
        }
        for (index, block) in blocks.iter().enumerate() {
            if block.kind == BlockKind::Residual {
                continue;
            }
            for (local, &global) in block.params.iter().enumerate() {
                if let Some(bound) = tone_increments.bound(layout, global) {
                    held[global] = bound.binds(
                        tone_increments.value(&params.theta, global),
                        gradients[index][local],
                    );
                }
            }
        }
        let mut seen = vec![false; layout.total];
        let mut outer: Vec<usize> = Vec::new();
        let mut border: Vec<usize> = Vec::new();
        let mut images: Vec<Vec<usize>> = vec![Vec::new(); problem.images.len()];
        for block in blocks {
            if block.kind == BlockKind::Residual {
                continue;
            }
            for &global in &block.params {
                if seen[global] || held[global] {
                    continue;
                }
                seen[global] = true;
                match roles[global] {
                    Role::Exposure(image) | Role::Wb(image) => images[image].push(global),
                    Role::Mode(_) | Role::Clip => border.push(global),
                    Role::None => outer.push(global),
                }
            }
        }
        let outer_count = outer.len();
        let border_count = border.len();
        let mut joint_of = vec![u32::MAX; layout.total];
        let mut globals: Vec<usize> = Vec::new();
        for &global in outer.iter().chain(&border) {
            joint_of[global] = globals.len() as u32;
            globals.push(global);
        }
        let mut image_range = Vec::with_capacity(images.len());
        let mut image_width = 0usize;
        for globals_of_image in &images {
            let start = globals.len();
            for &global in globals_of_image {
                joint_of[global] = globals.len() as u32;
                globals.push(global);
            }
            image_range.push((start, globals_of_image.len()));
            image_width = image_width.max(globals_of_image.len());
        }
        let residual_active = blocks.iter().any(|block| block.kind == BlockKind::Residual);
        let residual_start = globals.len();
        let mut residual_count = 0usize;
        let mut residual_ridge = 0.0_f64;
        let mut residual_identity = 0.0_f64;
        let mut residual_local_of: Vec<u32> = Vec::new();
        let mut residual_globals: Vec<usize> = Vec::new();
        let mut residual_penalty_diagonal: Vec<f64> = Vec::new();
        let mut residual_penalty_entries: Vec<(u32, u32, f64)> = Vec::new();
        let mut residual_data_diagonal: Vec<f64> = Vec::new();
        let residuals = ResidualSamples::from_pass(pass);
        if residual_active {
            residual_ridge = 2.0 * lam(lambdas, BlockKind::Residual);
            residual_identity = identity_weight(BlockKind::Residual);
            let space = ResidualSpace::new(mask, residual_ridge);
            let data = residuals.diagonal();
            for &local in &space.globals {
                joint_of[layout.residual.start + local] = globals.len() as u32;
                globals.push(layout.residual.start + local);
                residual_data_diagonal.push(data[local]);
            }
            for &(row, column, value) in &space.penalty {
                residual_penalty_entries.push((
                    (residual_start + row as usize) as u32,
                    (residual_start + column as usize) as u32,
                    value,
                ));
            }
            residual_count = space.len();
            residual_globals = space.globals;
            residual_penalty_diagonal = space.diagonal;
            residual_local_of = space.local_of;
        }
        let dim = globals.len();

        let mut fixed = vec![0.0_f64; dim];
        let mut floor = vec![0.0_f64; dim];
        let mut rhs = vec![0.0_f64; dim];
        let mut data_diagonal = vec![0.0_f64; dim];
        let mut penalty_diagonal = vec![0.0_f64; dim];
        let mut penalty: Vec<(u32, u32, f64)> = Vec::new();
        let mut groups: Vec<JointGroup> = Vec::new();
        let mut tone_group = None;
        let mapped = |global: usize| {
            [
                (joint_of[global], 1.0),
                (
                    tone_increments
                        .beta(global)
                        .map_or(u32::MAX, |beta| joint_of[beta]),
                    -1.0,
                ),
            ]
        };
        for (index, block) in blocks.iter().enumerate() {
            if block.kind == BlockKind::Residual {
                continue;
            }
            let n = block.len();
            let lambda = block_lambda(block, lambdas);
            let (_, prior_curvature) = prior_terms(problem, roles, params, options, block);
            let identity = identity_curvature(layout, block);
            for (local, &global) in block.params.iter().enumerate() {
                let [(joint, _), (beta, _)] = mapped(global);
                let precision = prior_curvature[local] + identity[local];
                if joint != u32::MAX {
                    let joint = joint as usize;
                    fixed[joint] += precision;
                    floor[joint] = precision;
                    if is_response_kind(block.kind) {
                        floor[joint] += 2.0 * lambda;
                    }
                    data_diagonal[joint] = block.full_diagonal[local].max(0.0);
                    rhs[joint] = -gradients[index][local];
                }
                if beta != u32::MAX {
                    fixed[beta as usize] += precision;
                    if joint != u32::MAX && precision != 0.0 {
                        penalty.push((beta, joint, -precision));
                        penalty.push((joint, beta, -precision));
                    }
                }
                for (left, sign) in mapped(global) {
                    if left == u32::MAX {
                        continue;
                    }
                    for other in 0..n {
                        let value = lambda * penalties[index][local * n + other];
                        if value == 0.0 {
                            continue;
                        }
                        for (right, right_sign) in mapped(block.params[other]) {
                            if right != u32::MAX {
                                let entry = sign * right_sign * value;
                                penalty.push((left, right, entry));
                                if left == right {
                                    penalty_diagonal[left as usize] += entry;
                                }
                            }
                        }
                    }
                }
            }
            let locals: Vec<usize> = (0..n)
                .filter(|local| (joint_of[block.params[*local]] as usize) < outer_count)
                .collect();
            if locals.is_empty() {
                continue;
            }
            let start = joint_of[block.params[locals[0]]] as usize;
            for (offset, local) in locals.iter().enumerate() {
                debug_assert_eq!(joint_of[block.params[*local]] as usize, start + offset);
            }
            let width = locals.len();
            let mut matrix = vec![0.0_f64; width * width];
            if !tone_increments.is_empty() && block.kind == BlockKind::Tone {
                tone_group = Some((width, JointGroup { start, matrix }));
                continue;
            }
            // A robust model's operator and eliminated blocks carry the rank-1 term, so its
            // groups must too. The production metric is Gauss-Newton and uses the SPD block.
            let group_hessian = if robust {
                &block.hessian
            } else {
                &block.spd_hessian
            };
            for (row, &left) in locals.iter().enumerate() {
                for (column, &right) in locals.iter().enumerate() {
                    matrix[row * width + column] = data_scale * group_hessian[left * n + right]
                        + lambda * penalties[index][left * n + right];
                }
            }
            groups.push(JointGroup { start, matrix });
        }
        if residual_active {
            let theta = &params.theta[layout.residual.clone()];
            for (compact, &local) in residual_globals.iter().enumerate() {
                let joint = residual_start + compact;
                fixed[joint] = residual_identity;
                floor[joint] = residual_identity;
                data_diagonal[joint] = data_scale * residual_data_diagonal[compact];
                penalty_diagonal[joint] = residual_ridge * residual_penalty_diagonal[local];
                rhs[joint] = pass.residual_gradient[local]
                    - residual_ridge * laplacian_at(theta, local, &residual_penalty_diagonal)
                    - residual_identity * theta[local];
            }
            penalty.extend_from_slice(&residual_penalty_entries);
        }
        tone_increments.lower_floor(layout, &mut floor, &joint_of);
        if fixed
            .iter()
            .chain(floor.iter())
            .chain(rhs.iter())
            .chain(data_diagonal.iter())
            .any(|value| !value.is_finite())
        {
            if fit_diag() {
                for (label, values) in [
                    ("fixed", &fixed),
                    ("floor", &floor),
                    ("rhs", &rhs),
                    ("data diagonal", &data_diagonal),
                ] {
                    if let Some((index, value)) = values
                        .iter()
                        .enumerate()
                        .find(|(_, value)| !value.is_finite())
                    {
                        eprintln!(
                            "fit joint model nonfinite {label} joint {index} global {} value {value}",
                            globals[index]
                        );
                    }
                }
            }
            return Err(SolveFailure::Nonfinite);
        }

        let mut exposure_feasible = true;
        let gauge_rows = if matches!(tone_basis, ToneBasis::Realized) {
            let rows = capture_rows(
                problem,
                blocks.iter().any(|block| block.kind == BlockKind::Tone),
                |mode| seen[layout.mode_of(mode)],
            );
            if rows
                .iter()
                .flat_map(|row| &row.row)
                .any(|(global, _)| seen[*global])
            {
                exposure_feasible = self::exposure_feasible(params, &rows);
            }
            rows.into_iter()
                .map(|row| {
                    row.row
                        .into_iter()
                        .filter_map(|(index, weight)| {
                            let joint = joint_of[index];
                            (joint != u32::MAX).then_some((joint as usize, weight))
                        })
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };
        let exposure_gauge = ExposureGauge::new(gauge_rows, dim)?;
        exposure_gauge.project(&mut rhs);
        let joint_images: Vec<Vec<usize>> = images
            .iter()
            .map(|globals_of_image| {
                globals_of_image
                    .iter()
                    .map(|global| joint_of[*global] as usize)
                    .collect()
            })
            .collect();
        let mut accumulator =
            JointRowAccumulator::new(&joint_images, residual_start, outer_count, border_count)?;
        accumulator.tone_group = tone_group;
        Rc::get_mut(&mut accumulator.joint_image)
            .expect("unshared accumulator map")
            .resize(dim, u32::MAX);
        let mut rows = Vec::with_capacity(if pass.source.is_some() {
            0
        } else {
            pass.coupled_rows.len()
        });
        let row_source: Option<Rc<dyn JointRowSource>> = if let Some(source) = &pass.source {
            let binding = Rc::new(ordinary_rows::Binding {
                joint_of,
                tone_increments: tone_increments.clone(),
                image_of: Rc::clone(&accumulator.joint_image),
                images: images.len(),
                outer_count,
                border_count,
                residual_start,
                data_scale,
                second,
            });
            Some(source.bind(binding, &mut accumulator, robust, cache_payload)?)
        } else {
            let projection = row_source::Projection {
                joint_of: &joint_of,
                tone_increments: &tone_increments,
                image_of: &accumulator.joint_image,
                outer_count,
                border_count,
                residual_start,
                data_scale,
                second,
            };
            for row in &pass.coupled_rows {
                if let Some(row) = projection.project(row) {
                    rows.push(row);
                }
            }
            for row in &rows {
                accumulator.push(row, robust);
            }
            None
        };
        let JointRowAccumulator {
            image_outer,
            image_border,
            image_data,
            outer_border,
            border_data,
            joint_image,
            mut joint_local,
            tone_group,
            ..
        } = accumulator;
        joint_local.resize(dim, 0);
        if let Some((width, mut group)) = tone_group {
            for local in 0..width {
                data_diagonal[group.start + local] = group.matrix[local * width + local].max(0.0);
            }
            let range = group.start..group.start + width;
            for &(left, right, value) in &penalty {
                let (left, right) = (left as usize, right as usize);
                if range.contains(&left) && range.contains(&right) {
                    group.matrix[(left - group.start) * width + right - group.start] += value;
                }
            }
            let position = groups.partition_point(|other| other.start < group.start);
            groups.insert(position, group);
        }

        Ok(Self {
            images,
            globals,
            rows,
            row_source,
            tone_increments,
            exposure_gauge,
            exposure_feasible,
            rhs,
            fixed,
            floor,
            penalty,
            penalty_diagonal,
            data_diagonal,
            image_outer,
            image_border,
            image_data,
            outer_border,
            border_data,
            image_range,
            joint_image,
            joint_local,
            groups,
            outer_count,
            border_count,
            residual_start,
            residual_count,
            residual_local_of,
            residual_data_scale: data_scale,
            residuals,
            image_width,
            dim,
            robust,
            second,
        })
    }

    pub(crate) fn set_exposure_constraints(
        &mut self,
        rows: Vec<Vec<(usize, f64)>>,
    ) -> std::result::Result<(), SolveFailure> {
        self.exposure_gauge = ExposureGauge::new(rows, self.dim)?;
        self.exposure_gauge.project(&mut self.rhs);
        Ok(())
    }

    pub(crate) fn project_exposure(&self, values: &mut [f64]) {
        self.exposure_gauge.project(values);
    }

    /// Number of rows the row operators will consume.
    pub(crate) fn row_count(&self) -> usize {
        match &self.row_source {
            Some(source) => source.row_count(),
            None => self.rows.len(),
        }
    }

    /// A joint-row-only provider cannot supply compact residual data; the ordinary
    /// constructor binds both providers together.
    pub(crate) fn set_row_source(
        &mut self,
        source: Rc<dyn JointRowSource>,
    ) -> Result<(), SolveFailure> {
        if self.residual_count != 0 || !self.rows.is_empty() {
            return Err(SolveFailure::Nonfinite);
        }
        self.row_source = Some(source);
        Ok(())
    }

    /// Visits the retained rows or the streamed provider, whichever is present.
    fn visit_rows(&self, visitor: &mut dyn FnMut(&JointRow)) -> Result<(), SolveFailure> {
        match &self.row_source {
            Some(source) => source.visit(visitor),
            None => {
                for row in &self.rows {
                    visitor(row);
                }
                Ok(())
            }
        }
    }

    pub(crate) fn uncertainty_inverse(
        &self,
        held: &[bool],
    ) -> Result<uncertainty::ProjectedInverse> {
        let n = self.dim;
        let mut h = vec![0.0; n * n];
        let mut observed = Vec::new();
        self.visit_rows(&mut |row| {
            observed.clear();
            observed.extend(
                row.columns
                    .iter()
                    .map(|&(_, derivative)| row.observed.transform(derivative)),
            );
            let penalty = row.penalty.as_ref();
            let gn = penalty.and_then(JointRowPenalty::gn);
            for (a, &(column, _)) in row.columns.iter().enumerate() {
                let i = column as usize;
                if held[i] {
                    continue;
                }
                for (b, &(column, _)) in row.columns.iter().enumerate() {
                    let j = column as usize;
                    if held[j] {
                        continue;
                    }
                    h[i * n + j] += row.weight * dot3(observed[a], observed[b])
                        + gn.map_or(0.0, |matrix| {
                            let payload = penalty.expect("penalty present");
                            penalty_pair_flat(matrix, payload.axis(a), payload.axis(b))
                        });
                }
            }
        })
        .map_err(|_| FitError::UncertaintySolve)?;
        for (index, &value) in self.fixed.iter().enumerate() {
            h[index * n + index] += value;
        }
        for &(row, column, value) in &self.penalty {
            h[row as usize * n + column as usize] += value;
        }
        uncertainty::projected_inverse(h, held, self.exposure_gauge.rows.clone())
    }

    pub(crate) fn uncertainty_prior_action(&self, z: &[f64], out: &mut [f64]) {
        for ((out, fixed), z) in out.iter_mut().zip(&self.fixed).zip(z) {
            *out = fixed * z;
        }
        for &(row, column, value) in &self.penalty {
            out[row as usize] += value * z[column as usize];
        }
    }

    pub(crate) fn uncertainty_apply(&self, z: &[f64], out: &mut [f64]) {
        self.uncertainty_prior_action(z, out);
        let result = self.visit_rows(&mut |row| {
            let mut projected = [0.0; 3];
            let penalty = row.penalty.as_ref();
            let gn = penalty.and_then(JointRowPenalty::gn);
            let mut axes = [0.0; DOMAIN_AXES];
            for (position, &(column, derivative)) in row.columns.iter().enumerate() {
                let value = z[column as usize];
                for a in 0..3 {
                    projected[a] += value * derivative[a];
                }
                if gn.is_some() {
                    let axis = penalty.expect("penalty present").axis(position);
                    for a in 0..DOMAIN_AXES {
                        axes[a] += value * axis[a];
                    }
                }
            }
            let projected = row.observed.action(projected);
            let mut penalty_projected = [0.0; DOMAIN_AXES];
            if let Some(gn) = gn {
                for a in 0..DOMAIN_AXES {
                    for b in 0..DOMAIN_AXES {
                        penalty_projected[a] += gn[a * DOMAIN_AXES + b] * axes[b];
                    }
                }
            }
            for (position, &(column, derivative)) in row.columns.iter().enumerate() {
                let mut value = row.weight * dot3(derivative, projected);
                if gn.is_some() {
                    value += crate::solve::dot(
                        penalty.expect("penalty present").axis(position),
                        &penalty_projected,
                    );
                }
                out[column as usize] += value;
            }
        });
        if result.is_err() {
            out.fill(f64::NAN);
        }
    }

    /// Retained-row curvature: GN, the Student-t correction when `self.robust`, the
    /// penalty, and the prediction's second derivative when `self.second`.
    pub(crate) fn apply_rows(&self, v: &[f64], out: &mut [f64]) {
        self.apply_rows_with(v, out, true);
    }

    /// [`Self::apply_rows`] with the second-order term forced on or off.
    pub(crate) fn apply_rows_with(&self, v: &[f64], out: &mut [f64], with_second: bool) {
        let second = self.second && with_second;
        let robust_flag = self.robust;
        let residual_start = self.residual_start;
        let failed = {
            let mut visit = |row: &JointRow| {
                let penalty = row.penalty.as_ref();
                let exact = penalty.and_then(|penalty| penalty.exact());
                let second_row = second.then(|| {
                    row.second
                        .as_deref()
                        .expect("second-order rows retain their payload")
                });
                let mut projected = [0.0_f64; 3];
                let mut robust_projection = 0.0_f64;
                let mut axis_projection = [0.0_f64; DOMAIN_AXES];
                let mut layer_direction = [0.0_f64; 9];
                let mut tint_a_direction = 0.0_f64;
                let mut tint_b_direction = 0.0_f64;
                for (position, (column, derivative)) in row.columns.iter().enumerate() {
                    let value = v[*column as usize];
                    projected[0] += derivative[0] * value;
                    projected[1] += derivative[1] * value;
                    projected[2] += derivative[2] * value;
                    robust_projection += row.robust_terms[position] * value;
                    if exact.is_some()
                        && let Some(payload) = penalty
                    {
                        for (axis, total) in axis_projection.iter_mut().enumerate() {
                            *total += payload.axis(position)[axis] * value;
                        }
                    }
                    if let Some(payload) = second_row {
                        let weights = payload.layer_weights[position];
                        for (k, direction) in layer_direction.iter_mut().enumerate().take(3) {
                            *direction += weights[k] * value;
                        }
                        match payload.layers[position] {
                            Some(Layer::TintA) => {
                                tint_a_direction += payload.layer_slopes[position] * value;
                            }
                            Some(Layer::TintB) => {
                                tint_b_direction += payload.layer_slopes[position] * value;
                            }
                            Some(layer) if layer.index() >= 3 => {
                                layer_direction[layer.index()] += weights[3] * value;
                            }
                            _ => {}
                        }
                    }
                }
                let weight = row.weight;
                let robust = if robust_flag { row.robust } else { 0.0 };
                let mut residual_projected = [0.0_f64; 3];
                let mut residual_robust = 0.0_f64;
                let mut residual_axis = [0.0_f64; DOMAIN_AXES];
                for (local, derivative, robust_term, axis) in &row.residual_columns {
                    let value = v[residual_start + *local as usize];
                    residual_projected[0] += derivative[0] * value;
                    residual_projected[1] += derivative[1] * value;
                    residual_projected[2] += derivative[2] * value;
                    residual_robust += robust_term * value;
                    for (slot, total) in residual_axis.iter_mut().enumerate() {
                        *total += axis[slot] * value;
                    }
                }
                let mut penalty_projection = [0.0_f64; DOMAIN_AXES];
                let mut residual_penalty = [0.0_f64; DOMAIN_AXES];
                if let Some(exact) = exact {
                    for a in 0..DOMAIN_AXES {
                        for b in 0..DOMAIN_AXES {
                            penalty_projection[a] +=
                                exact[a * DOMAIN_AXES + b] * axis_projection[b];
                            residual_penalty[a] += exact[a * DOMAIN_AXES + b] * residual_axis[b];
                        }
                    }
                }
                let mut layer_curvature = [0.0_f64; 9];
                if let Some(payload) = second_row {
                    for (k, value) in layer_curvature.iter_mut().enumerate() {
                        let mut total = 0.0;
                        for (l, direction) in layer_direction.iter().enumerate() {
                            total += payload.prediction[k * 9 + l] * direction;
                        }
                        *value = total;
                    }
                }
                for (position, (column, derivative)) in row.columns.iter().enumerate() {
                    let mut penalty_value = 0.0;
                    if exact.is_some()
                        && let Some(payload) = penalty
                    {
                        for (slot, value) in payload.axis(position).iter().enumerate() {
                            penalty_value +=
                                value * (penalty_projection[slot] + residual_penalty[slot]);
                        }
                    }
                    let mut total = weight * dot3(*derivative, projected)
                        + robust * row.robust_terms[position] * robust_projection
                        + penalty_value
                        + weight * dot3(*derivative, residual_projected)
                        + robust * row.robust_terms[position] * residual_robust;
                    if let Some(payload) = second_row {
                        let layer = payload.layers[position];
                        let slope = payload.layer_slopes[position];
                        let value = v[*column as usize];
                        let weights = payload.layer_weights[position];
                        total += weights[0] * layer_curvature[0]
                            + weights[1] * layer_curvature[1]
                            + weights[2] * layer_curvature[2];
                        if let Some(layer) = layer
                            && layer.index() >= 3
                        {
                            total += weights[3] * layer_curvature[layer.index()];
                        }
                        total += match layer {
                            Some(Layer::Tone) => {
                                let channel = weights[0];
                                payload.motion[0] * slope * value
                                    + payload.motion[1]
                                        * (payload.tint[0] * channel * layer_direction[0]
                                            + payload.tint[2] * slope * value
                                            + channel * tint_a_direction)
                                    + payload.motion[2]
                                        * (payload.tint[1] * channel * layer_direction[0]
                                            + payload.tint[3] * slope * value
                                            + channel * tint_b_direction)
                            }
                            Some(Layer::TintA) => payload.motion[1] * slope * layer_direction[0],
                            Some(Layer::TintB) => payload.motion[2] * slope * layer_direction[0],
                            _ => 0.0,
                        };
                    }
                    out[*column as usize] += total;
                }
                for (local, derivative, robust_term, axis) in &row.residual_columns {
                    let mut penalty_value = 0.0;
                    if exact.is_some() {
                        for (slot, value) in axis.iter().enumerate() {
                            penalty_value += value * penalty_projection[slot];
                        }
                    }
                    let mut total = weight * dot3(*derivative, projected)
                        + robust * robust_term * robust_projection
                        + penalty_value;
                    if robust != 0.0 {
                        total += robust * robust_term * residual_robust;
                    }
                    out[residual_start + *local as usize] += total;
                }
            };
            self.visit_rows(&mut visit).is_err()
        };
        if failed {
            out.fill(f64::NAN);
        }
    }

    /// Undamped joint curvature: retained rows, the fixed diagonal and `λ·P`.
    pub(crate) fn apply_undamped(&self, v: &[f64], out: &mut [f64]) {
        self.apply_undamped_with(v, out, true);
    }

    /// [`Self::apply_undamped`] with the second-order term forced on or off.
    pub(crate) fn apply_undamped_with(&self, v: &[f64], out: &mut [f64], with_second: bool) {
        out.fill(0.0);
        self.apply_rows_with(v, out, with_second);
        if self.residual_count > 0
            && self
                .apply_residual_data(
                    &v[self.residual_start..self.residual_start + self.residual_count],
                    &mut out[self.residual_start..self.residual_start + self.residual_count],
                    false,
                )
                .is_err()
        {
            out.fill(f64::NAN);
            return;
        }
        for (index, slot) in out.iter_mut().enumerate() {
            *slot += self.fixed[index] * v[index];
        }
        for &(row, column, value) in &self.penalty {
            out[row as usize] += value * v[column as usize];
        }
    }

    /// Curvature over the compact free block.
    fn apply_residual_data(
        &self,
        v: &[f64],
        out: &mut [f64],
        positive: bool,
    ) -> Result<(), SolveFailure> {
        let local = |global| {
            let local = self.residual_local_of[global];
            (local != u32::MAX).then_some(local as usize)
        };
        let complete = self.residuals.visit(&mut |sample| {
            residual_sample_accumulate(
                sample,
                v,
                out,
                self.residual_data_scale,
                &local,
                &|sample| {
                    if positive {
                        &sample.penalty_gn
                    } else {
                        &sample.penalty_curvature
                    }
                },
            );
            true
        });
        if complete {
            Ok(())
        } else {
            Err(SolveFailure::Nonfinite)
        }
    }

    /// Positive Gauss-Newton curvature: retained rows and residual data with `penalty_gn`,
    /// the fixed diagonal and `λ·P`.
    pub(crate) fn apply_positive(&self, v: &[f64], out: &mut [f64]) {
        out.fill(0.0);
        self.apply_rows_positive(v, out);
        if self.residual_count > 0
            && self
                .apply_residual_data(
                    &v[self.residual_start..self.residual_start + self.residual_count],
                    &mut out[self.residual_start..self.residual_start + self.residual_count],
                    true,
                )
                .is_err()
        {
            out.fill(f64::NAN);
            return;
        }
        for (index, slot) in out.iter_mut().enumerate() {
            *slot += self.fixed[index] * v[index];
        }
        for &(row, column, value) in &self.penalty {
            out[row as usize] += value * v[column as usize];
        }
        self.project_exposure(out);
    }

    /// Retained-row part of [`Self::apply_positive`].
    fn apply_rows_positive(&self, v: &[f64], out: &mut [f64]) {
        let robust_flag = self.robust;
        let residual_start = self.residual_start;
        let failed = {
            let mut visit = |row: &JointRow| {
                let penalty = row.penalty.as_ref();
                let gn = penalty.and_then(|penalty| penalty.gn());
                let mut projected = [0.0_f64; 3];
                let mut robust_projection = 0.0_f64;
                let mut axis_projection = [0.0_f64; DOMAIN_AXES];
                for (position, (column, derivative)) in row.columns.iter().enumerate() {
                    let value = v[*column as usize];
                    projected[0] += derivative[0] * value;
                    projected[1] += derivative[1] * value;
                    projected[2] += derivative[2] * value;
                    robust_projection += row.robust_terms[position] * value;
                    if gn.is_some()
                        && let Some(payload) = penalty
                    {
                        for (axis, total) in axis_projection.iter_mut().enumerate() {
                            *total += payload.axis(position)[axis] * value;
                        }
                    }
                }
                let weight = row.weight;
                let robust = if robust_flag { row.robust } else { 0.0 };
                let mut residual_projected = [0.0_f64; 3];
                let mut residual_robust = 0.0_f64;
                let mut residual_axis = [0.0_f64; DOMAIN_AXES];
                for (local, derivative, robust_term, axis) in &row.residual_columns {
                    let value = v[residual_start + *local as usize];
                    residual_projected[0] += derivative[0] * value;
                    residual_projected[1] += derivative[1] * value;
                    residual_projected[2] += derivative[2] * value;
                    residual_robust += robust_term * value;
                    for (slot, total) in residual_axis.iter_mut().enumerate() {
                        *total += axis[slot] * value;
                    }
                }
                let mut penalty_projection = [0.0_f64; DOMAIN_AXES];
                let mut residual_penalty = [0.0_f64; DOMAIN_AXES];
                if let Some(gn) = gn {
                    for a in 0..DOMAIN_AXES {
                        for b in 0..DOMAIN_AXES {
                            penalty_projection[a] += gn[a * DOMAIN_AXES + b] * axis_projection[b];
                            residual_penalty[a] += gn[a * DOMAIN_AXES + b] * residual_axis[b];
                        }
                    }
                }
                for (position, (column, derivative)) in row.columns.iter().enumerate() {
                    let mut penalty_value = 0.0;
                    if gn.is_some()
                        && let Some(payload) = penalty
                    {
                        for (slot, value) in payload.axis(position).iter().enumerate() {
                            penalty_value +=
                                value * (penalty_projection[slot] + residual_penalty[slot]);
                        }
                    }
                    let total = weight * dot3(*derivative, projected)
                        + robust * row.robust_terms[position] * robust_projection
                        + penalty_value
                        + weight * dot3(*derivative, residual_projected)
                        + robust * row.robust_terms[position] * residual_robust;
                    out[*column as usize] += total;
                }
                for (local, derivative, robust_term, axis) in &row.residual_columns {
                    let mut penalty_value = 0.0;
                    if gn.is_some() {
                        for (slot, value) in axis.iter().enumerate() {
                            penalty_value += value * penalty_projection[slot];
                        }
                    }
                    let mut total = weight * dot3(*derivative, projected)
                        + robust * robust_term * robust_projection
                        + penalty_value;
                    if robust != 0.0 {
                        total += robust * robust_term * residual_robust;
                    }
                    out[residual_start + *local as usize] += total;
                }
            };
            self.visit_rows(&mut visit).is_err()
        };
        if failed {
            out.fill(f64::NAN);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum AnalyticFailure {
    MissingPrediction,
    Prediction(crate::predict::CurvatureError),
    Nonfinite,
    InvalidMetric,
    InvalidObjective,
}

impl AnalyticFailure {
    fn label(self) -> &'static str {
        match self {
            Self::MissingPrediction => "missing-prediction",
            Self::Prediction(error) => match error {
                crate::predict::CurvatureError::NonFinite => "prediction-nonfinite",
                crate::predict::CurvatureError::Singular => "prediction-singular",
                crate::predict::CurvatureError::Domain => "prediction-domain",
                crate::predict::CurvatureError::ScratchTooSmall => "prediction-scratch-too-small",
                crate::predict::CurvatureError::Length => "prediction-length",
            },
            Self::Nonfinite => "nonfinite",
            Self::InvalidMetric => "invalid-metric",
            Self::InvalidObjective => "invalid-objective",
        }
    }
}

#[derive(Default)]
struct AnalyticProductScratch {
    direction: Vec<f64>,
    product: Vec<f64>,
    prediction: crate::predict::CurvatureScratch,
}

#[derive(Default)]
struct FinalScratch {
    hessian: AnalyticProductScratch,
    solver: crate::trust_region::BoundedScratch,
    positive_solver: crate::trust_region::BoundedScratch,
    gradient: Vec<f64>,
    diagonal: Vec<f64>,
    /// `θ` and the box bound of each joint coordinate.
    values: Vec<f64>,
    bounds: Vec<Option<crate::layout::Bound>>,
    effective: Vec<f64>,
    product: Vec<f64>,
    cauchy_effective: Vec<f64>,
    cauchy_product: Vec<f64>,
    positive_effective: Vec<f64>,
    positive_product: Vec<f64>,
    /// `g` with the coordinates on a bound zeroed.
    free_gradient: Vec<f64>,
    /// `P M⁻¹ P g` for the coupled preconditioner `M`, with `P` zeroing the coordinates on a bound.
    preconditioned_gradient: Vec<f64>,
    coupled: CoupledScratch,
    trial: Option<Params>,
    cauchy_trial: Option<Params>,
    positive_trial: Option<Params>,
}

struct AnalyticModel<'a, 'b> {
    metric: &'a JointModel<'b>,
    rows: &'a [crate::problem::HessianRow],
    source: Option<&'a ordinary_rows::OrdinaryRows>,
    scale: f64,
    total: usize,
}

impl<'a, 'b> AnalyticModel<'a, 'b> {
    fn new(
        metric: &'a JointModel<'b>,
        pass: &'a PassOutput,
        params: &Params,
        scale: f64,
    ) -> Result<Self, AnalyticFailure> {
        if pass.infeasible || !pass.cost.is_finite() {
            return Err(AnalyticFailure::InvalidObjective);
        }
        let missing = match pass.source.as_deref() {
            Some(source) => source.row_count() != pass.hessian_rows || !source.has_analytic(),
            None => {
                pass.coupled_rows.len() != pass.hessian_rows
                    || pass.coupled_rows.iter().any(|row| row.curvature.is_none())
            }
        };
        if missing {
            return Err(AnalyticFailure::MissingPrediction);
        }
        Ok(Self {
            metric,
            rows: &pass.coupled_rows,
            source: pass.source.as_deref(),
            scale,
            total: params.layout.total,
        })
    }

    fn prepare(&self, scratch: &mut FinalScratch) -> Result<(), AnalyticFailure> {
        let dim = self.metric.dim;
        scratch.gradient.resize(dim, 0.0);
        scratch.diagonal.resize(dim, 0.0);
        scratch.effective.resize(dim, 0.0);
        scratch.product.resize(dim, 0.0);
        scratch.cauchy_effective.resize(dim, 0.0);
        scratch.cauchy_product.resize(dim, 0.0);
        scratch.positive_effective.resize(dim, 0.0);
        scratch.positive_product.resize(dim, 0.0);
        scratch.preconditioned_gradient.resize(dim, 0.0);
        scratch.coupled.prepare(self.metric);
        scratch.hessian.direction.resize(self.total, 0.0);
        scratch.hessian.direction.fill(0.0);
        scratch.hessian.product.resize(self.total, 0.0);
        for index in 0..dim {
            scratch.gradient[index] = -self.metric.rhs[index];
            let diagonal = self.metric.fixed[index]
                + self.metric.penalty_diagonal[index]
                + self.metric.data_diagonal[index];
            if !(diagonal.is_finite() && diagonal > 0.0) {
                return Err(AnalyticFailure::InvalidMetric);
            }
            scratch.diagonal[index] = diagonal;
        }
        if fit_diag() {
            let minimum = scratch
                .diagonal
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            eprintln!("fit metric diagonal minimum {minimum:.9e} joint {dim}");
        }
        if let Some(source) = self.source {
            source.visit_analytic(&mut |_, _, curvature| {
                curvature
                    .prepare_scratch(&mut scratch.hessian.prediction)
                    .map_err(AnalyticFailure::Prediction)
            })?;
        } else {
            for row in self.rows {
                row.curvature
                    .as_ref()
                    .ok_or(AnalyticFailure::MissingPrediction)?
                    .prepare_scratch(&mut scratch.hessian.prediction)
                    .map_err(AnalyticFailure::Prediction)?;
            }
        }
        Ok(())
    }

    fn apply(
        &self,
        direction: &[f64],
        out: &mut [f64],
        scratch: &mut AnalyticProductScratch,
    ) -> Result<(), AnalyticFailure> {
        self.metric.apply_undamped(direction, out);
        self.metric.tone_increments.pack_step(
            &mut scratch.direction,
            &self.metric.globals,
            direction,
        );
        scratch.product.fill(0.0);
        if let Some(source) = self.source {
            source.visit_analytic(&mut |terms, robust, curvature| {
                apply_analytic_row(terms.iter().copied(), robust, curvature, scratch)
            })?;
        } else {
            for row in self.rows {
                let terms = row
                    .columns
                    .iter()
                    .zip(&row.robust_terms)
                    .map(|((global, _), term)| (*global, *term))
                    .chain(
                        row.residual_columns
                            .iter()
                            .map(|(global, _, term, _)| (*global, *term)),
                    );
                let curvature = row
                    .curvature
                    .as_ref()
                    .ok_or(AnalyticFailure::MissingPrediction)?;
                apply_analytic_row(terms, row.robust, curvature, scratch)?;
            }
        }
        self.metric.tone_increments.transpose(&mut scratch.product);
        for (local, global) in self.metric.globals.iter().enumerate() {
            out[local] += self.scale * scratch.product[*global];
        }
        self.metric.project_exposure(out);
        if out.iter().any(|value| !value.is_finite()) {
            return Err(AnalyticFailure::Nonfinite);
        }
        Ok(())
    }
}

fn apply_analytic_row<I>(
    mut terms: I,
    robust: f64,
    curvature: &crate::predict::SampleCurvature,
    scratch: &mut AnalyticProductScratch,
) -> Result<(), AnalyticFailure>
where
    I: Iterator<Item = (u32, f64)> + Clone,
{
    let mut projection = 0.0;
    for (global, term) in terms.clone() {
        projection += term * scratch.direction[global as usize];
    }
    let radial = robust * projection;
    for (global, term) in terms.clone() {
        scratch.product[global as usize] += radial * term;
    }
    curvature
        .add_hvp_unchecked(
            &scratch.direction,
            &mut scratch.product,
            &mut scratch.prediction,
        )
        .map_err(AnalyticFailure::Prediction)?;
    if !terms.all(|(global, _)| scratch.product[global as usize].is_finite())
        || !curvature
            .touched()
            .all(|index| scratch.product[index].is_finite())
    {
        return Err(AnalyticFailure::Prediction(
            crate::predict::CurvatureError::NonFinite,
        ));
    }
    Ok(())
}

/// Buffers shared by the reduced operator and its preconditioner.
struct JointScratch<'a> {
    joint: &'a mut [f64],
    joint_out: &'a mut [f64],
    image: &'a mut [f64],
    border: &'a mut [f64],
}

fn scratch_buffer(model: &JointModel<'_>) -> Vec<f64> {
    let image = model.images.len() * model.image_width.max(1);
    vec![0.0_f64; 2 * model.dim + image + model.border_count.max(1)]
}

fn split_scratch<'a>(buffer: &'a mut [f64], model: &JointModel<'_>) -> JointScratch<'a> {
    let dim = model.dim;
    let border_count = model.border_count;
    let image = model.images.len() * model.image_width.max(1);
    let (first, rest) = buffer.split_at_mut(dim);
    let (second, rest) = rest.split_at_mut(dim);
    let (image, border) = rest.split_at_mut(image);
    JointScratch {
        joint: first,
        joint_out: second,
        image,
        border: &mut border[..border_count.max(1)],
    }
}

/// Symmetric Jacobi scaling `D⁻¹ᐟ² A D⁻¹ᐟ²` before Cholesky, with `D = diag(A)`.
/// Takes the matrix by value so the scaling happens in the caller's buffer.
fn scaled_factor(mut factor: Vec<f64>, width: usize) -> Option<(Vec<f64>, Vec<f64>)> {
    let mut scale = vec![1.0_f64; width];
    for row in 0..width {
        let diagonal = factor[row * width + row];
        if !(diagonal.is_finite() && diagonal > 0.0) {
            return None;
        }
        scale[row] = libm::sqrt(diagonal);
    }
    for row in 0..width {
        for column in 0..width {
            factor[row * width + column] /= scale[row] * scale[column];
        }
    }
    factor_in_place(&mut factor, width).then_some((factor, scale))
}

/// The branch production selected for one preconditioner group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreconditionerChoice {
    Reduced,
    Block,
    Diagonal,
    Prior,
}

impl PreconditionerChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Reduced => "reduced",
            Self::Block => "block",
            Self::Diagonal => "diagonal",
            Self::Prior => "prior",
        }
    }
}

/// The branch selected for one preconditioner group.
#[cfg_attr(not(feature = "synth"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreconditionerGroupChoice {
    pub start: usize,
    pub width: usize,
    pub choice: PreconditionerChoice,
}

/// Observes the selected group branch without changing the factorization or branch order.
trait PreconditionerObserver {
    fn group_choice(&mut self, _start: usize, _width: usize, _choice: PreconditionerChoice) {}
}

struct NoPreconditionerObserver;

impl PreconditionerObserver for NoPreconditionerObserver {}

#[derive(Default)]
pub(crate) struct CoupledScratch {
    reduced: Vec<f64>,
    reduced_out: Vec<f64>,
    border: Vec<f64>,
    image: Vec<f64>,
    gauge: Vec<f64>,
}

impl CoupledScratch {
    pub(crate) fn new(model: &JointModel<'_>) -> Self {
        let mut scratch = Self::default();
        scratch.prepare(model);
        scratch
    }

    fn prepare(&mut self, model: &JointModel<'_>) {
        let reduced = model.outer_count + model.residual_count;
        self.reduced.resize(reduced, 0.0);
        self.reduced_out.resize(reduced, 0.0);
        self.border.resize(model.border_count, 0.0);
        self.image.resize(model.image_width, 0.0);
        self.gauge.resize(model.exposure_gauge.rows.len(), 0.0);
    }
}

/// The damped joint system with the per-image blocks and the border eliminated.
pub(crate) struct JointSolve {
    image_factor: Vec<Vec<f64>>,
    border_factor: Vec<f64>,
    /// Eliminated outer/border coupling, `q × k`.
    outer_border: Vec<f64>,
    /// Eliminated residual/border coupling, `nr × k`.
    residual_border: Vec<f64>,
    /// Reduced right-hand side over `(y, r)`.
    reduced_rhs: Vec<f64>,
    /// Reduced right-hand side over the border, before the `S_ss` solve.
    border_rhs: Vec<f64>,
    /// `(start, width, scaled factor, Jacobi scale)` of each outer preconditioner block.
    groups: Vec<(usize, usize, Vec<f64>, Vec<f64>)>,
    /// Jacobi diagonal of the residual block.
    residual_diagonal: Vec<f64>,
    damping: f64,
    zero_border: Vec<f64>,
    gauge_columns: Vec<Vec<f64>>,
    gauge_factor: Vec<f64>,
}

impl JointSolve {
    pub(crate) fn new(model: &JointModel<'_>, damping: f64) -> Result<Self, SolveFailure> {
        Self::build_observed(model, damping, &mut NoPreconditionerObserver)
    }

    fn build_observed<O: PreconditionerObserver>(
        model: &JointModel<'_>,
        damping: f64,
        observer: &mut O,
    ) -> Result<Self, SolveFailure> {
        let q = model.outer_count;
        let k = model.border_count;
        let nr = model.residual_count;
        let res = model.residual_start;
        // Retained rows keep the per-image index; a streamed source answers image
        // queries directly and must not materialize an expanded row index.
        let mut rows_by_image: Vec<Vec<usize>> = Vec::new();
        if model.row_source.is_none() {
            rows_by_image = vec![Vec::new(); model.images.len()];
            for (index, row) in model.rows.iter().enumerate() {
                if let Some(slot) = row.image {
                    rows_by_image[slot as usize].push(index);
                }
            }
        }
        let mut image_factor = Vec::with_capacity(model.images.len());
        let mut image_border_solved = Vec::with_capacity(model.images.len());
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                image_factor.push(Vec::new());
                image_border_solved.push(Vec::new());
                continue;
            }
            let (start, _) = model.image_range[index];
            let mut factor = model.image_data[index].clone();
            for row in 0..m {
                factor[row * m + row] += model.fixed[start + row]
                    + damping * model.data_diagonal[start + row].max(1e-12);
            }
            if !factor_in_place(&mut factor, m) {
                return Err(SolveFailure::Factorization("image"));
            }
            let mut solved = vec![0.0_f64; m * k];
            for column in 0..k {
                let mut values = vec![0.0_f64; m];
                for row in 0..m {
                    values[row] = model.image_border[index][row * k + column];
                }
                solve_in_place(&factor, m, &mut values);
                for row in 0..m {
                    solved[row * k + column] = values[row];
                }
            }
            image_factor.push(factor);
            image_border_solved.push(solved);
        }

        let mut border = model.border_data.clone();
        for row in 0..k {
            border[row * k + row] +=
                model.fixed[q + row] + damping * model.data_diagonal[q + row].max(1e-12);
        }
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let solved = &image_border_solved[index];
            for row in 0..m {
                for left in 0..k {
                    let value = model.image_border[index][row * k + left];
                    for right in 0..k {
                        border[left * k + right] -= value * solved[row * k + right];
                    }
                }
            }
        }
        let mut border_factor = border;
        if k > 0 && !factor_in_place(&mut border_factor, k) {
            return Err(SolveFailure::Factorization("border"));
        }

        let mut outer_border = model.outer_border.clone();
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let solved = &image_border_solved[index];
            for row in 0..m {
                for left in 0..q {
                    let value = model.image_outer[index][row * q + left];
                    for right in 0..k {
                        outer_border[left * k + right] -= value * solved[row * k + right];
                    }
                }
            }
        }

        let mut border_residual = vec![0.0_f64; nr * k];
        if nr > 0 && k > 0 {
            let robust = if model.robust { 1.0 } else { 0.0 };
            model.visit_rows(&mut |row| {
                if row.residual_columns.is_empty() {
                    return;
                }
                let penalty = row.penalty.as_ref();
                let exact = penalty.and_then(|penalty| penalty.exact());
                for (index, (joint, derivative)) in row.columns.iter().enumerate() {
                    let column = *joint as usize;
                    if column < q || column >= q + k {
                        continue;
                    }
                    let border = column - q;
                    for (local, residual_derivative, residual_robust, residual_axis) in
                        &row.residual_columns
                    {
                        let mut curvature = 0.0;
                        if let (Some(exact), Some(payload)) = (exact, penalty) {
                            curvature =
                                penalty_pair_flat(exact, payload.axis(index), residual_axis);
                        }
                        border_residual[*local as usize * k + border] += row.weight
                            * dot3(*derivative, *residual_derivative)
                            + robust * row.robust * row.robust_terms[index] * residual_robust
                            + curvature;
                    }
                }
            })?;
            let mut coupling = Vec::new();
            let mut values = vec![0.0_f64; model.image_width.max(1)];
            for index in 0..model.images.len() {
                let m = model.images[index].len();
                if m == 0 {
                    continue;
                }
                let matched = match &model.row_source {
                    Some(source) => {
                        coupling.resize(m * nr, 0.0);
                        image_residual_coupling_source(
                            model,
                            source.as_ref(),
                            index,
                            &mut coupling,
                        )?
                    }
                    None => {
                        if rows_by_image[index].is_empty() {
                            continue;
                        }
                        coupling.resize(m * nr, 0.0);
                        image_residual_coupling(model, &rows_by_image[index], index, &mut coupling);
                        rows_by_image[index].len()
                    }
                };
                if matched == 0 {
                    continue;
                }
                for local in 0..nr {
                    for row in 0..m {
                        values[row] = coupling[row * nr + local];
                    }
                    solve_in_place(&image_factor[index], m, &mut values[..m]);
                    for border in 0..k {
                        let mut sum = 0.0_f64;
                        for row in 0..m {
                            sum += model.image_border[index][row * k + border] * values[row];
                        }
                        border_residual[local * k + border] -= sum;
                    }
                }
            }
        }

        let mut outer_rhs = model.rhs[..q].to_vec();
        let mut border_rhs = model.rhs[q..q + k].to_vec();
        let mut residual_rhs = model.rhs[res..res + nr].to_vec();
        let mut image_value = vec![0.0_f64; model.images.len() * model.image_width.max(1)];
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let (start, _) = model.image_range[index];
            let base = index * model.image_width.max(1);
            image_value[base..base + m].copy_from_slice(&model.rhs[start..start + m]);
            solve_in_place(&image_factor[index], m, &mut image_value[base..base + m]);
        }
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let base = index * model.image_width.max(1);
            for row in 0..m {
                let value = image_value[base + row];
                for left in 0..q {
                    outer_rhs[left] -= model.image_outer[index][row * q + left] * value;
                }
                for right in 0..k {
                    border_rhs[right] -= model.image_border[index][row * k + right] * value;
                }
            }
        }
        image_residual_product(model, &image_value, &mut residual_rhs, -1.0)?;
        let reduced_border = border_rhs.clone();
        if k > 0 {
            solve_in_place(&border_factor, k, &mut border_rhs);
            for left in 0..q {
                let mut sum = 0.0_f64;
                for right in 0..k {
                    sum += outer_border[left * k + right] * border_rhs[right];
                }
                outer_rhs[left] -= sum;
            }
            for local in 0..nr {
                let mut sum = 0.0_f64;
                for right in 0..k {
                    sum += border_residual[local * k + right] * border_rhs[right];
                }
                residual_rhs[local] -= sum;
            }
        }
        let mut reduced_rhs = Vec::with_capacity(q + nr);
        reduced_rhs.extend_from_slice(&outer_rhs);
        reduced_rhs.extend_from_slice(&residual_rhs);

        let mut schur_diagonal = vec![0.0_f64; q];
        let mut image_outer_solved: Vec<Vec<f64>> = Vec::with_capacity(model.images.len());
        let mut column = vec![0.0_f64; model.image_width.max(1)];
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                image_outer_solved.push(Vec::new());
                continue;
            }
            let factor = &image_factor[index];
            let mut solved = vec![0.0_f64; m * q];
            for left in 0..q {
                for row in 0..m {
                    column[row] = model.image_outer[index][row * q + left];
                }
                solve_in_place(factor, m, &mut column[..m]);
                let mut sum = 0.0_f64;
                for row in 0..m {
                    sum += column[row] * column[row];
                    solved[row * q + left] = column[row];
                }
                schur_diagonal[left] += sum;
            }
            image_outer_solved.push(solved);
        }

        let mut groups = Vec::with_capacity(model.groups.len());
        let mut correction = Vec::new();
        for group in &model.groups {
            let width = (group.matrix.len() as f64).sqrt() as usize;
            let start = group.start;
            // `group.matrix` already carries the exact `λP` block.
            let mut matrix = group.matrix.clone();
            for row in 0..width {
                let joint = start + row;
                matrix[row * width + row] +=
                    model.fixed[joint] + damping * model.data_diagonal[joint].max(1e-12);
            }
            // Principal block of the reduced operator.
            correction.clear();
            correction.resize(width * width, 0.0);
            for (index, globals_of_image) in model.images.iter().enumerate() {
                let m = globals_of_image.len();
                if m == 0 {
                    continue;
                }
                let solved = &image_outer_solved[index];
                for left in 0..width {
                    for right in 0..width {
                        let mut sum = 0.0_f64;
                        for row in 0..m {
                            sum += model.image_outer[index][row * q + start + left]
                                * solved[row * q + start + right];
                        }
                        correction[left * width + right] += sum;
                    }
                }
            }
            if k > 0 {
                let mut border_solved = vec![0.0_f64; width * k];
                for outer_index in 0..width {
                    let mut values = vec![0.0_f64; k];
                    for row in 0..k {
                        values[row] = outer_border[(start + outer_index) * k + row];
                    }
                    solve_in_place(&border_factor, k, &mut values);
                    for row in 0..k {
                        border_solved[outer_index * k + row] = values[row];
                    }
                }
                for left in 0..width {
                    for right in 0..width {
                        let mut sum = 0.0_f64;
                        for row in 0..k {
                            sum += outer_border[(start + left) * k + row]
                                * border_solved[right * k + row];
                        }
                        correction[left * width + right] += sum;
                    }
                }
            }
            for (slot, value) in matrix.iter_mut().zip(correction.iter()) {
                *slot -= value;
            }
            let mut choice = PreconditionerChoice::Reduced;
            let mut scaled = scaled_factor(matrix, width);
            if scaled.is_none() {
                // A principal block of the Schur complement is positive definite only when
                // the full reduced operator is.
                choice = PreconditionerChoice::Block;
                let mut unreduced = group.matrix.clone();
                for row in 0..width {
                    let joint = start + row;
                    unreduced[row * width + row] +=
                        model.fixed[joint] + damping * model.data_diagonal[joint].max(1e-12);
                }
                scaled = scaled_factor(unreduced, width);
            }
            if scaled.is_none() {
                choice = PreconditionerChoice::Diagonal;
                let mut diagonal = group.matrix.clone();
                for row in 0..width {
                    let joint = start + row;
                    let total = group.matrix[row * width + row].max(0.0)
                        + model.fixed[joint]
                        + damping * model.data_diagonal[joint].max(1e-12);
                    diagonal[row * width + row] = total - schur_diagonal[joint].min(0.5 * total);
                }
                scaled = scaled_factor(diagonal, width);
            }
            if scaled.is_none() {
                choice = PreconditionerChoice::Prior;
                let mut prior = vec![0.0_f64; width * width];
                for row in 0..width {
                    let joint = start + row;
                    prior[row * width + row] =
                        (model.fixed[joint] + model.penalty_diagonal[joint]).max(1e-12);
                }
                scaled = scaled_factor(prior, width);
            }
            let Some((factor, scale)) = scaled else {
                return Err(SolveFailure::Factorization("preconditioner"));
            };
            observer.group_choice(start, width, choice);
            if fit_diag() && choice != PreconditionerChoice::Reduced {
                eprintln!(
                    "fit preconditioner group {start}+{width} falls back to {}",
                    choice.label()
                );
            }
            groups.push((start, width, factor, scale));
        }

        let mut residual_diagonal = vec![0.0_f64; nr];
        for local in 0..nr {
            let joint = res + local;
            residual_diagonal[local] = (model.fixed[joint]
                + model.penalty_diagonal[joint]
                + (1.0 + damping) * model.data_diagonal[joint].max(1e-12))
            .max(1e-12);
        }

        let mut solve = Self {
            image_factor,
            border_factor,
            outer_border,
            residual_border: border_residual,
            reduced_rhs,
            border_rhs: reduced_border,
            groups,
            residual_diagonal,
            damping,
            zero_border: vec![0.0_f64; k],
            gauge_columns: Vec::new(),
            gauge_factor: Vec::new(),
        };
        let gauge = &model.exposure_gauge;
        if !gauge.rows.is_empty() {
            let n = gauge.rows.len();
            let mut rhs = vec![0.0; model.dim];
            let mut scratch = CoupledScratch::new(model);
            for row in &gauge.rows {
                rhs.fill(0.0);
                for &(index, weight) in row {
                    rhs[index] = weight;
                }
                let mut column = vec![0.0; model.dim];
                solve.precondition_unconstrained(model, &rhs, &mut column, &mut scratch)?;
                solve.gauge_columns.push(column);
            }
            let mut factor = vec![0.0; n * n];
            for (i, row) in gauge.rows.iter().enumerate() {
                for (j, column) in solve.gauge_columns.iter().enumerate() {
                    factor[i * n + j] = ExposureGauge::dot(row, column);
                }
            }
            if !factor_in_place(&mut factor, n) {
                return Err(SolveFailure::Factorization("exposure gauge"));
            }
            solve.gauge_factor = factor;
        }
        Ok(solve)
    }

    /// Builds and records the selected group branch.
    #[cfg(all(test, feature = "synth"))]
    fn diagnostic(
        model: &JointModel<'_>,
        damping: f64,
    ) -> Result<(Self, Vec<PreconditionerGroupChoice>), SolveFailure> {
        struct Recorder(Vec<PreconditionerGroupChoice>);

        impl PreconditionerObserver for Recorder {
            fn group_choice(&mut self, start: usize, width: usize, choice: PreconditionerChoice) {
                self.0.push(PreconditionerGroupChoice {
                    start,
                    width,
                    choice,
                });
            }
        }

        let mut recorder = Recorder(Vec::new());
        let solve = Self::build_observed(model, damping, &mut recorder)?;
        Ok((solve, recorder.0))
    }

    /// The branch each preconditioner group selected.
    #[cfg(all(test, feature = "synth"))]
    pub(crate) fn group_choices(
        model: &JointModel<'_>,
    ) -> Result<Vec<PreconditionerGroupChoice>, SolveFailure> {
        Self::diagnostic(model, 0.0).map(|(_, choices)| choices)
    }

    /// `[[S_yy, S_ys, S_yr], [S_sy, S_ss, S_sr], [S_ry, S_rs, S_rr]]` applied to `(v_outer, v_border, v_residual)`, images eliminated.
    fn eliminated(
        &self,
        model: &JointModel<'_>,
        v_outer: &[f64],
        v_border: &[f64],
        v_residual: &[f64],
        out: &mut [f64],
        scratch: &mut JointScratch<'_>,
    ) {
        let q = model.outer_count;
        let k = model.border_count;
        let nr = model.residual_count;
        let res = model.residual_start;
        scratch.joint[..q].copy_from_slice(v_outer);
        scratch.joint[q..q + k].copy_from_slice(v_border);
        scratch.joint[q + k..res].fill(0.0);
        scratch.joint[res..res + nr].copy_from_slice(v_residual);
        scratch.joint_out.fill(0.0);
        model.apply_rows(scratch.joint, scratch.joint_out);
        for index in 0..q + k {
            out[index] = scratch.joint_out[index]
                + (model.fixed[index] + self.damping * model.data_diagonal[index].max(1e-12))
                    * scratch.joint[index];
        }
        if nr > 0 {
            out[res..res + nr].copy_from_slice(&scratch.joint_out[res..res + nr]);
            if model
                .apply_residual_data(v_residual, &mut out[res..res + nr], false)
                .is_err()
            {
                out.fill(f64::NAN);
                return;
            }
            for local in 0..nr {
                let joint = res + local;
                out[joint] += (model.fixed[joint]
                    + self.damping * model.data_diagonal[joint].max(1e-12))
                    * scratch.joint[joint];
            }
        }
        for &(row, column, value) in &model.penalty {
            out[row as usize] += value * scratch.joint[column as usize];
        }
        let width = model.image_width.max(1);
        scratch.image.fill(0.0);
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let base = index * width;
            for row in 0..m {
                let mut value = 0.0_f64;
                for left in 0..q {
                    value += model.image_outer[index][row * q + left] * v_outer[left];
                }
                for right in 0..k {
                    value += model.image_border[index][row * k + right] * v_border[right];
                }
                scratch.image[base + row] = value;
            }
        }
        if residual_image_product(model, v_residual, scratch.image, 1.0).is_err() {
            out.fill(f64::NAN);
            return;
        }
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let base = index * width;
            solve_in_place(
                &self.image_factor[index],
                m,
                &mut scratch.image[base..base + m],
            );
        }
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let base = index * width;
            for row in 0..m {
                let weight = scratch.image[base + row];
                for left in 0..q {
                    out[left] -= model.image_outer[index][row * q + left] * weight;
                }
                for right in 0..k {
                    out[q + right] -= model.image_border[index][row * k + right] * weight;
                }
            }
        }
        if image_residual_product(model, scratch.image, &mut out[res..res + nr], -1.0).is_err() {
            out.fill(f64::NAN);
        }
    }

    /// The reduced Schur operator over the outer and residual coordinates.
    fn apply_reduced(
        &self,
        model: &JointModel<'_>,
        v: &[f64],
        out: &mut [f64],
        eliminated: &mut [f64],
        scratch: &mut JointScratch<'_>,
    ) {
        let q = model.outer_count;
        let k = model.border_count;
        let nr = model.residual_count;
        let res = model.residual_start;
        self.eliminated(
            model,
            &v[..q],
            &self.zero_border,
            &v[q..q + nr],
            eliminated,
            scratch,
        );
        out[..q].copy_from_slice(&eliminated[..q]);
        out[q..q + nr].copy_from_slice(&eliminated[res..res + nr]);
        if k == 0 {
            return;
        }
        scratch.border.copy_from_slice(&eliminated[q..q + k]);
        solve_in_place(&self.border_factor, k, scratch.border);
        for left in 0..q {
            let mut sum = 0.0_f64;
            for right in 0..k {
                sum += self.outer_border[left * k + right] * scratch.border[right];
            }
            out[left] = eliminated[left] - sum;
        }
        for local in 0..nr {
            let mut sum = 0.0_f64;
            for right in 0..k {
                sum += self.residual_border[local * k + right] * scratch.border[right];
            }
            out[q + local] = eliminated[res + local] - sum;
        }
    }

    /// `(gᵀd)² / (2 dᵀBd)` for the preconditioned direction, a lower bound on `E`.
    fn energy_lower_bound(&self, model: &JointModel<'_>) -> f64 {
        if self.reduced_rhs.iter().all(|value| *value == 0.0) {
            return 0.0;
        }
        let q = model.outer_count;
        let nr = model.residual_count;
        let red = q + nr;
        let mut buffer = scratch_buffer(model);
        let mut scratch = split_scratch(&mut buffer, model);
        let mut direction = vec![0.0_f64; red];
        let mut product = vec![0.0_f64; red];
        let mut eliminated = vec![0.0_f64; model.dim];
        self.precondition(&self.reduced_rhs, &mut direction);
        self.apply_reduced(
            model,
            &direction,
            &mut product,
            &mut eliminated,
            &mut scratch,
        );
        let first = crate::solve::dot(&self.reduced_rhs, &direction);
        let curvature = crate::solve::dot(&direction, &product);
        if first.is_finite() && curvature.is_finite() && curvature > 0.0 {
            first * first / (2.0 * curvature)
        } else {
            f64::INFINITY
        }
    }

    fn precondition(&self, residual: &[f64], z: &mut [f64]) {
        for (start, width, factor, scale) in &self.groups {
            if *width == 0 {
                continue;
            }
            for index in 0..*width {
                z[*start + index] = residual[*start + index] / scale[index];
            }
            solve_in_place(factor, *width, &mut z[*start..*start + *width]);
            for index in 0..*width {
                z[*start + index] /= scale[index];
            }
        }
        let q = self.reduced_rhs.len() - self.residual_diagonal.len();
        for (local, diagonal) in self.residual_diagonal.iter().enumerate() {
            z[q + local] = residual[q + local] / diagonal.max(1e-12);
        }
    }

    /// `M⁻¹ r` for the joint metric factored as `Lᵀ diag(B_ii, K̃, Ŝ) L` by eliminating the
    /// images and then the border, with the reduced outer block replaced by its preconditioner
    /// groups `Ŝ` and the residual block decoupled at its Jacobi diagonal.
    pub(crate) fn precondition_coupled(
        &self,
        model: &JointModel<'_>,
        residual: &[f64],
        out: &mut [f64],
        scratch: &mut CoupledScratch,
    ) -> Result<(), SolveFailure> {
        self.precondition_unconstrained(model, residual, out, scratch)?;
        // The inverse restricted to ker C is M⁻¹ − M⁻¹Cᵀ(CM⁻¹Cᵀ)⁻¹CM⁻¹.
        let gauge = &model.exposure_gauge;
        if !gauge.rows.is_empty() {
            let coefficients = &mut scratch.gauge;
            for (value, row) in coefficients.iter_mut().zip(&gauge.rows) {
                *value = ExposureGauge::dot(row, out);
            }
            solve_in_place(&self.gauge_factor, coefficients.len(), coefficients);
            for (column, coefficient) in self.gauge_columns.iter().zip(coefficients.iter()) {
                for (value, correction) in out.iter_mut().zip(column) {
                    *value -= coefficient * correction;
                }
            }
            gauge.project(out);
        }
        Ok(())
    }

    fn precondition_unconstrained(
        &self,
        model: &JointModel<'_>,
        residual: &[f64],
        out: &mut [f64],
        scratch: &mut CoupledScratch,
    ) -> std::result::Result<(), SolveFailure> {
        let q = model.outer_count;
        let k = model.border_count;
        let nr = model.residual_count;
        let res = model.residual_start;
        let CoupledScratch {
            reduced,
            reduced_out,
            border,
            image,
            ..
        } = scratch;
        reduced[..q].copy_from_slice(&residual[..q]);
        reduced[q..q + nr].copy_from_slice(&residual[res..res + nr]);
        border.copy_from_slice(&residual[q..q + k]);
        for (index, globals) in model.images.iter().enumerate() {
            let width = globals.len();
            if width == 0 {
                continue;
            }
            let (start, _) = model.image_range[index];
            let solved = &mut out[start..start + width];
            solved.copy_from_slice(&residual[start..start + width]);
            solve_in_place(&self.image_factor[index], width, solved);
            for (row, value) in solved.iter().enumerate() {
                for left in 0..q {
                    reduced[left] -= model.image_outer[index][row * q + left] * value;
                }
                for right in 0..k {
                    border[right] -= model.image_border[index][row * k + right] * value;
                }
            }
        }
        if k > 0 {
            solve_in_place(&self.border_factor, k, border);
            for left in 0..q {
                let mut sum = 0.0_f64;
                for right in 0..k {
                    sum += self.outer_border[left * k + right] * border[right];
                }
                reduced[left] -= sum;
            }
        }
        self.precondition(reduced, reduced_out);
        out[..q].copy_from_slice(&reduced_out[..q]);
        out[res..res + nr].copy_from_slice(&reduced_out[q..q + nr]);
        if k > 0 {
            let correction = &mut out[q..q + k];
            for (right, entry) in correction.iter_mut().enumerate() {
                let mut sum = 0.0_f64;
                for left in 0..q {
                    sum += self.outer_border[left * k + right] * reduced_out[left];
                }
                *entry = sum;
            }
            solve_in_place(&self.border_factor, k, correction);
            for (entry, solved) in correction.iter_mut().zip(border.iter()) {
                *entry = solved - *entry;
            }
        }
        for (index, globals) in model.images.iter().enumerate() {
            let width = globals.len();
            if width == 0 {
                continue;
            }
            let (start, _) = model.image_range[index];
            let correction = &mut image[..width];
            for (row, entry) in correction.iter_mut().enumerate() {
                let mut sum = 0.0_f64;
                for left in 0..q {
                    sum += model.image_outer[index][row * q + left] * out[left];
                }
                for right in 0..k {
                    sum += model.image_border[index][row * k + right] * out[q + right];
                }
                *entry = sum;
            }
            solve_in_place(&self.image_factor[index], width, correction);
            for (entry, value) in out[start..start + width].iter_mut().zip(correction.iter()) {
                *entry -= value;
            }
        }
        if out.iter().any(|value| !value.is_finite()) {
            return Err(SolveFailure::Nonfinite);
        }
        Ok(())
    }

    /// Solve the damped joint system, recover the eliminated coordinates and report the
    /// explicit residual of the original joint system.
    fn solve(
        &self,
        model: &JointModel<'_>,
        tolerance: f64,
        radius: Option<f64>,
        warm: Option<&[f64]>,
    ) -> Result<JointSolution, SolveFailure> {
        if !model.exposure_gauge.rows.is_empty() {
            if radius.is_none() && self.damping == 0.0 {
                return self.solve_constrained(model, tolerance, warm, JOINT_CG_LIMIT);
            }
            return self.solve_constrained_trial(model, tolerance, radius);
        }
        self.solve_inner(model, tolerance, radius, warm)
    }

    fn solve_constrained(
        &self,
        model: &JointModel<'_>,
        tolerance: f64,
        warm: Option<&[f64]>,
        work_limit: usize,
    ) -> Result<JointSolution, SolveFailure> {
        use crate::solve::dot;
        let mut delta = vec![0.0; model.dim];
        let mut curvature = vec![0.0; model.dim];
        let mut residual: Vec<_> = model.rhs.iter().map(|value| -*value).collect();
        let mut z = vec![0.0; model.dim];
        let mut direction = vec![0.0; model.dim];
        let mut product = vec![0.0; model.dim];
        let mut coupled = CoupledScratch::new(model);
        let apply = |direction: &[f64], out: &mut [f64]| {
            model.apply_undamped(direction, out);
            model.exposure_gauge.project(out);
        };
        let precondition = |residual: &[f64], out: &mut [f64], scratch: &mut CoupledScratch| {
            self.precondition_coupled(model, residual, out, scratch)?;
            let rho = dot(residual, out);
            if rho.is_finite() && rho >= 0.0 {
                Ok(rho)
            } else {
                Err(SolveFailure::Nonfinite)
            }
        };
        let norm = dot(&model.rhs, &model.rhs);
        let initial = precondition(&residual, &mut z, &mut coupled)?;
        let mut rho = initial;
        let mut iterations = 0;
        let mut warmed = false;
        let mut warm_error = norm;
        let mut warm_decisive = false;
        if let Some(warm) = warm.filter(|values| values.len() == model.dim) {
            delta.copy_from_slice(warm);
            model.exposure_gauge.project(&mut delta);
            apply(&delta, &mut curvature);
            iterations += 1;
            for index in 0..model.dim {
                residual[index] = curvature[index] - model.rhs[index];
            }
            model.exposure_gauge.project(&mut residual);
            let error = dot(&residual, &residual);
            if error < norm {
                rho = precondition(&residual, &mut z, &mut coupled)?;
                warmed = true;
                warm_error = error;
                if model
                    .floor
                    .iter()
                    .all(|floor| floor.is_finite() && *floor > 0.0)
                {
                    let lower = (dot(&model.rhs, &delta) - 0.5 * dot(&delta, &curvature)).max(0.0);
                    let correction: f64 = residual
                        .iter()
                        .zip(&model.floor)
                        .map(|(value, floor)| value * value / floor)
                        .sum();
                    warm_decisive = lower > STATIONARY_DECREMENT_NATS
                        || lower + 0.5 * correction <= STATIONARY_DECREMENT_NATS;
                }
            } else {
                delta.fill(0.0);
                curvature.fill(0.0);
                for (value, rhs) in residual.iter_mut().zip(&model.rhs) {
                    *value = -*rhs;
                }
                rho = precondition(&residual, &mut z, &mut coupled)?;
            }
        }
        for (p, z) in direction.iter_mut().zip(&z) {
            *p = -*z;
        }
        let mut converged = norm == 0.0;
        while !converged && !warm_decisive && iterations < work_limit {
            if rho <= 0.0 {
                break;
            }
            apply(&direction, &mut product);
            iterations += 1;
            let denominator = dot(&direction, &product);
            if !denominator.is_finite() || denominator <= 0.0 {
                return Err(SolveFailure::NonpositiveCurvature);
            }
            let alpha = -dot(&residual, &direction) / denominator;
            if !alpha.is_finite() || alpha <= 0.0 {
                break;
            }
            for index in 0..model.dim {
                delta[index] += alpha * direction[index];
                residual[index] += alpha * product[index];
            }
            let next = precondition(&residual, &mut z, &mut coupled)?;
            if next <= 0.0 || libm::sqrt(next / initial) <= tolerance {
                if iterations >= work_limit {
                    break;
                }
                apply(&delta, &mut curvature);
                iterations += 1;
                for index in 0..model.dim {
                    residual[index] = -model.rhs[index] + curvature[index];
                }
                rho = precondition(&residual, &mut z, &mut coupled)?;
                if libm::sqrt(rho / initial) <= tolerance {
                    converged = true;
                    break;
                }
                for (p, z) in direction.iter_mut().zip(&z) {
                    *p = -*z;
                }
            } else {
                let beta = next / rho;
                for (p, z) in direction.iter_mut().zip(&z) {
                    *p = -*z + beta * *p;
                }
                rho = next;
            }
        }
        model.exposure_gauge.project(&mut delta);
        apply(&delta, &mut curvature);
        for index in 0..model.dim {
            residual[index] = model.rhs[index] - curvature[index];
        }
        if !converged || warmed {
            model.exposure_gauge.project(&mut residual);
            iterations += 1;
        }
        let error = dot(&residual, &residual);
        let relative_residual = libm::sqrt(error / norm.max(1e-300));
        if !relative_residual.is_finite() {
            return Err(SolveFailure::Nonfinite);
        }
        let warm_iterate = if converged && !warmed {
            None
        } else if error < warm_error {
            Some(delta.clone())
        } else if warmed {
            warm.map(<[f64]>::to_vec)
        } else {
            // The minimum-residual step along the tangent gradient improves on zero.
            direction.copy_from_slice(&model.rhs);
            model.exposure_gauge.project(&mut direction);
            apply(&direction, &mut product);
            iterations += 1;
            let alpha = dot(&model.rhs, &product) / dot(&product, &product);
            for value in &mut direction {
                *value *= alpha;
            }
            Some(direction)
        };
        #[cfg(test)]
        let prediction = dot(&model.rhs, &delta) - 0.5 * dot(&delta, &curvature);
        Ok(JointSolution {
            warm: warm_iterate,
            projected_residual: (!converged || warmed).then_some(residual),
            delta,
            curvature,
            #[cfg(test)]
            prediction,
            iterations,
            relative_residual,
            failure: (!converged).then_some(SolveFailure::WorkLimit),
        })
    }

    fn solve_constrained_trial(
        &self,
        model: &JointModel<'_>,
        tolerance: f64,
        radius: Option<f64>,
    ) -> Result<JointSolution, SolveFailure> {
        use crate::trust_region::{TrustRegionError, TrustRegionTermination};
        let mut scratch = crate::trust_region::TrustRegionScratch::default();
        let mut coupled = CoupledScratch::new(model);
        let gradient: Vec<_> = model.rhs.iter().map(|value| -*value).collect();
        let solution = crate::trust_region::solve(
            &gradient,
            crate::TrustRadius::checked(radius.unwrap_or(1e100)).ok_or(SolveFailure::Nonfinite)?,
            JOINT_CG_LIMIT,
            tolerance,
            |direction, out| {
                model.apply_undamped(direction, out);
                for (index, value) in out.iter_mut().enumerate() {
                    *value +=
                        self.damping * model.data_diagonal[index].max(1e-12) * direction[index];
                }
                model.exposure_gauge.project(out);
                Ok::<(), SolveFailure>(())
            },
            |residual, out| self.precondition_coupled(model, residual, out, &mut coupled),
            &mut scratch,
        )
        .map_err(|failure| match failure {
            TrustRegionError::WorkLimit { .. } => SolveFailure::WorkLimit,
            TrustRegionError::Hessian(error) | TrustRegionError::Preconditioner(error) => error,
            _ => SolveFailure::Nonfinite,
        })?;
        let mut delta = solution.step.to_vec();
        model.exposure_gauge.project(&mut delta);
        let mut curvature = vec![0.0; model.dim];
        model.apply_undamped(&delta, &mut curvature);
        model.exposure_gauge.project(&mut curvature);
        let mut error = 0.0;
        let mut scale = 0.0;
        for index in 0..model.dim {
            let residual = model.rhs[index]
                - curvature[index]
                - self.damping * model.data_diagonal[index].max(1e-12) * delta[index];
            error += residual * residual;
            scale += model.rhs[index] * model.rhs[index];
        }
        #[cfg(test)]
        let prediction =
            crate::solve::dot(&model.rhs, &delta) - 0.5 * crate::solve::dot(&delta, &curvature);
        Ok(JointSolution {
            delta,
            curvature,
            #[cfg(test)]
            prediction,
            iterations: solution.iterations,
            relative_residual: libm::sqrt(error / scale.max(1e-300)),
            failure: (solution.termination != TrustRegionTermination::Stationary
                && solution.termination != TrustRegionTermination::ZeroGradient)
                .then_some(SolveFailure::WorkLimit),
            warm: None,
            projected_residual: None,
        })
    }

    fn solve_inner(
        &self,
        model: &JointModel<'_>,
        tolerance: f64,
        radius: Option<f64>,
        warm: Option<&[f64]>,
    ) -> Result<JointSolution, SolveFailure> {
        let q = model.outer_count;
        let k = model.border_count;
        let nr = model.residual_count;
        let res = model.residual_start;
        let red = q + nr;
        let dim = model.dim;
        let mut x = vec![0.0_f64; red];
        let mut residual = self.reduced_rhs.clone();
        let mut product = vec![0.0_f64; red];
        let mut eliminated = vec![0.0_f64; dim];
        let mut buffer = scratch_buffer(model);
        let mut scratch = split_scratch(&mut buffer, model);

        let norm: f64 = crate::solve::dot(&self.reduced_rhs, &self.reduced_rhs);
        if !norm.is_finite() {
            return Err(SolveFailure::Nonfinite);
        }
        let mut warmed = false;
        if let Some(values) = warm.filter(|values| values.len() == red) {
            x.copy_from_slice(values);
            self.apply_reduced(model, &x, &mut product, &mut eliminated, &mut scratch);
            let mut error = 0.0_f64;
            for index in 0..red {
                residual[index] = self.reduced_rhs[index] - product[index];
                error += residual[index] * residual[index];
            }
            if error.is_finite() && error < norm {
                warmed = true;
            } else {
                x.fill(0.0);
                residual.copy_from_slice(&self.reduced_rhs);
            }
        }
        let mut iterations = 0usize;
        let mut stalled = false;
        if residual.iter().any(|value| *value != 0.0) {
            let mut z = vec![0.0_f64; red];
            let mut direction = vec![0.0_f64; red];
            self.precondition(&residual, &mut z);
            direction.copy_from_slice(&z);
            let mut rz = crate::solve::dot(&residual, &z);
            if !(rz.is_finite() && rz > 0.0) {
                return Err(SolveFailure::Nonfinite);
            }
            let mut target = rz * tolerance * tolerance;
            let mut checked = 0usize;
            let mut stagnant = 0usize;
            let mut previous = f64::INFINITY;
            loop {
                if iterations >= JOINT_CG_LIMIT {
                    stalled = true;
                    break;
                }
                let recursive = rz <= target;
                let chunk = (warmed && iterations == 0)
                    || iterations.saturating_sub(checked) >= JOINT_CG_CHUNK;
                if recursive || chunk {
                    self.apply_reduced(model, &x, &mut product, &mut eliminated, &mut scratch);
                    let mut error = 0.0_f64;
                    for index in 0..red {
                        residual[index] = self.reduced_rhs[index] - product[index];
                        error += residual[index] * residual[index];
                    }
                    let relative = (error / norm.max(1e-300)).sqrt();
                    if !relative.is_finite() {
                        return Err(SolveFailure::Nonfinite);
                    }
                    if relative <= tolerance {
                        break;
                    }
                    if chunk {
                        stagnant = if relative > 0.999 * previous {
                            stagnant + 1
                        } else {
                            0
                        };
                        if stagnant >= 3 {
                            stalled = true;
                            break;
                        }
                        previous = relative;
                    }
                    checked = iterations;
                    self.precondition(&residual, &mut z);
                    let reset = crate::solve::dot(&residual, &z);
                    if !(reset.is_finite() && reset > 0.0) {
                        return Err(SolveFailure::Nonfinite);
                    }
                    direction.copy_from_slice(&z);
                    rz = reset;
                    target = rz * tolerance * tolerance;
                    if recursive {
                        continue;
                    }
                }
                self.apply_reduced(
                    model,
                    &direction,
                    &mut product,
                    &mut eliminated,
                    &mut scratch,
                );
                let curvature = crate::solve::dot(&direction, &product);
                if !curvature.is_finite() {
                    return Err(SolveFailure::Nonfinite);
                }
                if curvature <= 0.0 {
                    return Err(SolveFailure::NonpositiveCurvature);
                }
                iterations += 1;
                let step = rz / curvature;
                crate::solve::scaled_add(&mut x, &direction, step);
                for index in 0..red {
                    residual[index] -= step * product[index];
                }
                self.precondition(&residual, &mut z);
                let next = crate::solve::dot(&residual, &z);
                if !next.is_finite() {
                    return Err(SolveFailure::Nonfinite);
                }
                let beta = next / rz;
                for index in 0..red {
                    direction[index] = z[index] + beta * direction[index];
                }
                rz = next;
            }
        }

        let mut delta = vec![0.0_f64; dim];
        delta[..q].copy_from_slice(&x[..q]);
        delta[res..res + nr].copy_from_slice(&x[q..]);
        self.eliminated(
            model,
            &x[..q],
            &self.zero_border,
            &x[q..],
            &mut eliminated,
            &mut scratch,
        );
        let mut border_delta = vec![0.0_f64; k];
        for index in 0..k {
            border_delta[index] = self.border_rhs[index] - eliminated[q + index];
        }
        if k > 0 {
            solve_in_place(&self.border_factor, k, &mut border_delta);
        }
        delta[q..q + k].copy_from_slice(&border_delta);
        let width = model.image_width.max(1);
        scratch.image.fill(0.0);
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let (start, _) = model.image_range[index];
            let base = index * width;
            for row in 0..m {
                let mut value = model.rhs[start + row];
                for left in 0..q {
                    value -= model.image_outer[index][row * q + left] * x[left];
                }
                for right in 0..k {
                    value -= model.image_border[index][row * k + right] * border_delta[right];
                }
                scratch.image[base + row] = value;
            }
        }
        residual_image_product(model, &x[q..], scratch.image, -1.0)?;
        for (index, globals_of_image) in model.images.iter().enumerate() {
            let m = globals_of_image.len();
            if m == 0 {
                continue;
            }
            let (start, _) = model.image_range[index];
            let base = index * width;
            solve_in_place(
                &self.image_factor[index],
                m,
                &mut scratch.image[base..base + m],
            );
            delta[start..start + m].copy_from_slice(&scratch.image[base..base + m]);
        }

        if delta.iter().any(|value| !value.is_finite()) {
            return Err(SolveFailure::Nonfinite);
        }
        let mut curvature = vec![0.0_f64; dim];
        model.apply_undamped(&delta, &mut curvature);
        for (index, value) in curvature.iter_mut().enumerate() {
            *value += self.damping * model.data_diagonal[index].max(1e-12) * delta[index];
        }
        let mut error = 0.0_f64;
        let mut scale = 0.0_f64;
        for index in 0..dim {
            let value = curvature[index] - model.rhs[index];
            error += value * value;
            scale += model.rhs[index] * model.rhs[index];
        }
        let relative_residual = (error / scale.max(1e-300)).sqrt();
        if !relative_residual.is_finite() {
            return Err(SolveFailure::Nonfinite);
        }
        if fit_diag() {
            eprintln!(
                "fit coupled residual relative {relative_residual:.3e} tolerance {tolerance:.3e} iterations {iterations} stalled {stalled} dim {dim} residual_coords {}",
                model.residual_count
            );
        }
        if fit_diag() && (stalled || relative_residual > tolerance) {
            let mut parts: Vec<(String, f64, f64)> = Vec::new();
            let mut push = |label: String, from: usize, to: usize| {
                let mut squared = 0.0_f64;
                let mut rhs_squared = 0.0_f64;
                let mut peak = 0.0_f64;
                for index in from..to {
                    let value = curvature[index] - model.rhs[index];
                    squared += value * value;
                    rhs_squared += model.rhs[index] * model.rhs[index];
                    peak = peak.max(value.abs());
                }
                parts.push((label, squared.sqrt(), rhs_squared.sqrt().max(peak)));
            };
            let mut cursor = 0usize;
            for (start, width, _, _) in &self.groups {
                if *start > cursor {
                    push(format!("gap {cursor}"), cursor, *start);
                }
                push(format!("group {start}+{width}"), *start, *start + *width);
                cursor = *start + *width;
            }
            if cursor < q {
                push(format!("outer tail {cursor}"), cursor, q);
            }
            if nr > 0 {
                push("residual".to_string(), res, res + nr);
            }
            if k > 0 {
                push("border".to_string(), q, q + k);
            }
            for (index, (start, width)) in model.image_range.iter().enumerate() {
                if *width > 0 {
                    push(format!("image {index}"), *start, *start + *width);
                }
            }
            eprintln!(
                "fit joint residual {relative_residual:.3e} tolerance {tolerance:.3e} iterations {iterations} stalled {stalled} damping {:.3e} q {q} k {k}",
                self.damping
            );
            for (label, residual_norm, rhs_norm) in parts {
                if residual_norm > 1e-9 * rhs_norm.max(1e-300) {
                    eprintln!(
                        "fit joint residual {label} {residual_norm:.6e} of rhs {rhs_norm:.6e} ratio {:.3e}",
                        residual_norm / rhs_norm.max(1e-300)
                    );
                }
            }
        }

        if let Some(radius) = radius {
            clamp_values(&mut delta, radius);
            model.apply_undamped(&delta, &mut curvature);
        } else {
            for (index, value) in curvature.iter_mut().enumerate() {
                *value -= self.damping * model.data_diagonal[index].max(1e-12) * delta[index];
            }
        }
        #[cfg(test)]
        let prediction =
            crate::solve::dot(&model.rhs, &delta) - 0.5 * crate::solve::dot(&delta, &curvature);
        Ok(JointSolution {
            delta,
            curvature,
            #[cfg(test)]
            prediction,
            iterations,
            relative_residual,
            failure: stalled.then_some(SolveFailure::WorkLimit),
            warm: Some(x),
            projected_residual: None,
        })
    }
}

/// Adds one row's `B_ur` entries for `slot` to `out`, `m × nr`, row-major.
fn accumulate_image_residual_coupling(
    model: &JointModel<'_>,
    row: &JointRow,
    slot: usize,
    robust: f64,
    out: &mut [f64],
) {
    let nr = model.residual_count;
    if row.residual_columns.is_empty() {
        return;
    }
    let penalty = row.penalty.as_ref();
    let exact = penalty.and_then(|penalty| penalty.exact());
    for (position, (joint, derivative)) in row.columns.iter().enumerate() {
        if model.joint_image[*joint as usize] != slot as u32 {
            continue;
        }
        let local = model.joint_local[*joint as usize] as usize;
        for (residual_local, residual_derivative, residual_robust, residual_axis) in
            &row.residual_columns
        {
            let mut curvature = 0.0;
            if let (Some(exact), Some(payload)) = (exact, penalty) {
                curvature = penalty_pair_flat(exact, payload.axis(position), residual_axis);
            }
            out[local * nr + *residual_local as usize] += row.weight
                * dot3(*derivative, *residual_derivative)
                + robust * row.robust * row.robust_terms[position] * residual_robust
                + curvature;
        }
    }
}

/// `B_ur` for one image over the given retained rows, `m × nr`, row-major.
fn image_residual_coupling(model: &JointModel<'_>, rows: &[usize], slot: usize, out: &mut [f64]) {
    let nr = model.residual_count;
    let m = model.images[slot].len();
    out.fill(0.0);
    if nr == 0 || m == 0 {
        return;
    }
    let robust = if model.robust { 1.0 } else { 0.0 };
    for &index in rows {
        accumulate_image_residual_coupling(model, &model.rows[index], slot, robust, out);
    }
}

/// `B_ur` for one image over a streamed source, `m × nr`, row-major.
///
/// Returns the number of rows the source matched so an image with no rows keeps the
/// retained path's skip semantics without materializing an index copy.
fn image_residual_coupling_source(
    model: &JointModel<'_>,
    source: &dyn JointRowSource,
    slot: usize,
    out: &mut [f64],
) -> Result<usize, SolveFailure> {
    let nr = model.residual_count;
    let m = model.images[slot].len();
    out.fill(0.0);
    if nr == 0 || m == 0 {
        return Ok(0);
    }
    let robust = if model.robust { 1.0 } else { 0.0 };
    let mut matched = 0usize;
    source.visit_image(slot as u32, &mut |row| {
        matched += 1;
        accumulate_image_residual_coupling(model, row, slot, robust, out);
    })?;
    Ok(matched)
}

/// `B_ur v` added to the per-image values, scaled by `sign`.
///
/// A source failure poisons the whole image output with NaN; it never leaves a partial
/// product for the caller to consume.
fn residual_image_product(
    model: &JointModel<'_>,
    v_residual: &[f64],
    image: &mut [f64],
    sign: f64,
) -> Result<(), SolveFailure> {
    let nr = model.residual_count;
    if nr == 0 {
        return Ok(());
    }
    let width = model.image_width.max(1);
    let robust = if model.robust { 1.0 } else { 0.0 };
    let result = model.visit_rows(&mut |row| {
        if row.residual_columns.is_empty() {
            return;
        }
        let Some(slot) = row.image else { return };
        let penalty = row.penalty.as_ref();
        let exact = penalty.and_then(|penalty| penalty.exact());
        let mut projected = [0.0_f64; 3];
        let mut residual_robust = 0.0_f64;
        let mut residual_axis = [0.0_f64; DOMAIN_AXES];
        for (local, derivative, robust_term, axis) in &row.residual_columns {
            let value = v_residual[*local as usize];
            projected[0] += derivative[0] * value;
            projected[1] += derivative[1] * value;
            projected[2] += derivative[2] * value;
            residual_robust += robust_term * value;
            for (slot, total) in residual_axis.iter_mut().enumerate() {
                *total += axis[slot] * value;
            }
        }
        let base = slot as usize * width;
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            if model.joint_image[*joint as usize] != slot {
                continue;
            }
            let local = model.joint_local[*joint as usize] as usize;
            let mut curvature = 0.0;
            if let (Some(exact), Some(payload)) = (exact, penalty) {
                curvature = penalty_pair_flat(exact, payload.axis(position), &residual_axis);
            }
            image[base + local] += sign
                * (row.weight * dot3(*derivative, projected)
                    + robust * row.robust * row.robust_terms[position] * residual_robust
                    + curvature);
        }
    });
    if let Err(error) = result {
        image.fill(f64::NAN);
        return Err(error);
    }
    Ok(())
}

/// `B_ru w` added to the residual output, scaled by `sign`.
///
/// A source failure poisons the whole residual output with NaN; it never leaves a partial
/// product for the caller to consume.
fn image_residual_product(
    model: &JointModel<'_>,
    image: &[f64],
    out_residual: &mut [f64],
    sign: f64,
) -> Result<(), SolveFailure> {
    let nr = model.residual_count;
    if nr == 0 {
        return Ok(());
    }
    let width = model.image_width.max(1);
    let robust = if model.robust { 1.0 } else { 0.0 };
    let result = model.visit_rows(&mut |row| {
        if row.residual_columns.is_empty() {
            return;
        }
        let Some(slot) = row.image else { return };
        let penalty = row.penalty.as_ref();
        let exact = penalty.and_then(|penalty| penalty.exact());
        let base = slot as usize * width;
        let mut projected = [0.0_f64; 3];
        let mut robust_projection = 0.0_f64;
        let mut axis_projection = [0.0_f64; DOMAIN_AXES];
        for (position, (joint, derivative)) in row.columns.iter().enumerate() {
            if model.joint_image[*joint as usize] != slot {
                continue;
            }
            let value = image[base + model.joint_local[*joint as usize] as usize];
            projected[0] += derivative[0] * value;
            projected[1] += derivative[1] * value;
            projected[2] += derivative[2] * value;
            robust_projection += row.robust_terms[position] * value;
            if exact.is_some()
                && let Some(payload) = penalty
            {
                for (axis, total) in axis_projection.iter_mut().enumerate() {
                    *total += payload.axis(position)[axis] * value;
                }
            }
        }
        for (local, derivative, robust_term, residual_axis) in &row.residual_columns {
            let mut curvature = 0.0;
            if let Some(exact) = exact {
                curvature = penalty_pair_flat(exact, &axis_projection, residual_axis);
            }
            out_residual[*local as usize] += sign
                * (row.weight * dot3(*derivative, projected)
                    + robust * row.robust * robust_term * robust_projection
                    + curvature);
        }
    });
    if let Err(error) = result {
        out_residual.fill(f64::NAN);
        return Err(error);
    }
    Ok(())
}

struct JointSolution {
    /// Joint-coordinate step.
    delta: Vec<f64>,
    /// `B δ` under the undamped joint model.
    curvature: Vec<f64>,
    /// `-g·δ - ½ δᵀBδ`.
    #[cfg(test)]
    prediction: f64,
    iterations: usize,
    /// Relative residual of the damped joint system after nuisance recovery.
    relative_residual: f64,
    /// Set when the iteration limit or the stall detector stopped the solve early.
    failure: Option<SolveFailure>,
    /// Tangent coordinates when constrained, reduced `(outer, residual)` coordinates otherwise.
    warm: Option<Vec<f64>>,
    /// Explicit tangent residual retained on constrained exhaustion.
    projected_residual: Option<Vec<f64>>,
}

#[allow(clippy::too_many_arguments)]
fn print_cost_breakdown(
    problem: &Problem,
    params: &Params,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    options: &FitOptions,
    pass: &PassOutput,
) {
    let prior = prior_cost(problem, params, options);
    let mut penalty_total = 0.0_f64;
    let mut identity_total = 0.0_f64;
    let mut residual_total = 0.0_f64;
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Residual {
            residual_total += residual_cost(
                &problem.layout,
                &params.theta,
                lam(lambdas, BlockKind::Residual),
            );
            continue;
        }
        let penalty = block_lambda(block, lambdas)
            * penalty_value(&params.theta, &block.params, &penalties[index]);
        let identity = identity_cost(&problem.layout, block, &params.theta);
        penalty_total += penalty;
        identity_total += identity;
        if penalty.abs() + identity.abs() > 1e-6 * prior.abs().max(1.0) {
            eprintln!(
                "fit cost block {:?} penalty {penalty:.9e} identity {identity:.9e}",
                block.kind
            );
        }
    }
    eprintln!(
        "fit cost likelihood {:.12e} prior {prior:.9e} penalty {penalty_total:.9e} identity {identity_total:.9e} residual {residual_total:.9e}",
        pass.cost
    );
    for (index, image) in problem.images.iter().enumerate() {
        let nuisance = params.image(index);
        let mode = image.mode.map_or(0.0, |slot| params.mode_offset(slot));
        if nuisance[0].abs() + nuisance[1].abs() + nuisance[2].abs() + mode.abs() > 5.0 {
            eprintln!(
                "fit cost image {index} exposure {:.6e} wb {:.6e} {:.6e} mode {mode:.6e} hint {:.6e}",
                nuisance[0], nuisance[1], nuisance[2], image.exposure_hint
            );
        }
    }
    let sigma: Vec<f64> = (0..problem.contributors.len())
        .map(|index| params.sigma(index))
        .collect();
    eprintln!("fit cost sigma {sigma:?} clip k {:.6e}", params.clip_k());
}

#[allow(clippy::too_many_arguments)]
fn print_block_gradients(
    label: &str,
    layout: &Layout,
    problem: &Problem,
    params: &Params,
    options: &FitOptions,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    roles: &[Role],
) {
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Residual || block.params.is_empty() {
            continue;
        }
        let lambda = block_lambda(block, lambdas);
        let gradients = block_gradients(
            layout,
            problem,
            params,
            options,
            block,
            &penalties[index],
            lambda,
            roles,
        );
        let (peak, worst) = gradients.iter().enumerate().fold(
            (0.0_f64, None),
            |(largest, worst), (local, gradient)| {
                if gradient.abs() > largest {
                    (gradient.abs(), Some(block.params[local]))
                } else {
                    (largest, worst)
                }
            },
        );
        let theta = worst.map_or(f64::NAN, |global| params.theta[global]);
        eprintln!(
            "fit {label} block {:?} gradient {peak:.9e} param {worst:?} theta {theta:.9e}",
            block.kind
        );
    }
}

/// Outcome of one block's damped Newton solve.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BlockStep {
    /// The block system factored; the value is the predicted reduction.
    Solved(f64),
    /// The block system could not be factorized; `step` was left untouched.
    Failed,
}

#[allow(clippy::too_many_arguments)]
fn solve_gauged_blocks(
    problem: &Problem,
    roles: &[Role],
    params: &Params,
    options: &FitOptions,
    blocks: &[BlockAcc],
    penalties: &[Vec<f64>],
    lambdas: &StageLambdas,
    damping: f64,
    data_scale: f64,
    step_limit: StepLimit,
    step: &mut [f64],
) {
    let layout = &problem.layout;
    let free_look = blocks.iter().any(|block| block.kind == BlockKind::Tone);
    let free_mode = |mode| {
        blocks
            .iter()
            .any(|block| block.local[layout.mode_of(mode)] != u32::MAX)
    };
    let mut rows = exposure_rows(problem, free_look, free_mode);
    for row in &mut rows {
        row.retain(|(global, _)| blocks.iter().any(|block| block.local[*global] != u32::MAX));
    }
    let Ok(gauge) = ExposureGauge::new(rows, layout.total) else {
        return;
    };
    let k = gauge.rows.len();
    let mut columns = vec![vec![0.0; layout.total]; k];
    let mut gauged = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Residual {
            continue;
        }
        let (prior_gradient, prior_curvature) = prior_terms(problem, roles, params, options, block);
        if !gauge
            .rows
            .iter()
            .flatten()
            .any(|(global, _)| block.local[*global] != u32::MAX)
        {
            solve_block(
                layout,
                block,
                step,
                &penalties[index],
                &prior_gradient,
                &prior_curvature,
                params,
                lambdas,
                damping,
                data_scale,
                step_limit,
            );
            continue;
        }
        let n = block.len();
        let (a, rhs) = block_system(
            layout,
            block,
            &penalties[index],
            &prior_gradient,
            &prior_curvature,
            params,
            block_lambda(block, lambdas),
            damping,
            data_scale,
            step_limit,
        );
        if block.kind == BlockKind::Nuisance && solve_nuisance_schur(layout, block, &a, &rhs, step)
        {
            let mut local = rhs;
            for (row, column) in gauge.rows.iter().zip(&mut columns) {
                local.fill(0.0);
                for &(global, weight) in row {
                    let position = block.local[global];
                    if position != u32::MAX {
                        local[position as usize] = weight;
                    }
                }
                if local.iter().any(|value| *value != 0.0) {
                    let solved = solve_nuisance_schur(layout, block, &a, &local, column);
                    debug_assert!(solved);
                }
            }
            gauged.extend_from_slice(&block.params);
            continue;
        }
        let mut factor = a;
        if !factor_in_place(&mut factor, n) {
            continue;
        }
        let mut local = rhs;
        solve_in_place(&factor, n, &mut local);
        for (&global, value) in block.params.iter().zip(&local) {
            step[global] = *value;
        }
        for (row, column) in gauge.rows.iter().zip(&mut columns) {
            local.fill(0.0);
            for &(global, weight) in row {
                let position = block.local[global];
                if position != u32::MAX {
                    local[position as usize] = weight;
                }
            }
            solve_in_place(&factor, n, &mut local);
            for (&global, value) in block.params.iter().zip(&local) {
                column[global] = *value;
            }
        }
        gauged.extend_from_slice(&block.params);
    }
    // Enforce Cδ = 0 in the staged block metric (docs/02 §4).
    if !gauged.is_empty() {
        let mut factor = vec![0.0; k * k];
        for (i, row) in gauge.rows.iter().enumerate() {
            for (j, column) in columns.iter().enumerate() {
                factor[i * k + j] = ExposureGauge::dot(row, column);
            }
        }
        if !factor_in_place(&mut factor, k) {
            for global in gauged {
                step[global] = 0.0;
            }
            return;
        }
        let mut coefficients: Vec<_> = gauge
            .rows
            .iter()
            .map(|row| ExposureGauge::dot(row, step))
            .collect();
        solve_in_place(&factor, k, &mut coefficients);
        for (column, coefficient) in columns.iter().zip(coefficients) {
            for &global in &gauged {
                step[global] -= coefficient * column[global];
            }
        }
        gauge.project(step);
        if step_limit == StepLimit::PerBlock {
            clamp_block_step(step, &gauged, STEP_RADIUS);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn solve_block(
    layout: &Layout,
    block: &BlockAcc,
    step: &mut [f64],
    penalty: &[f64],
    prior_gradient: &[f64],
    prior_curvature: &[f64],
    params: &Params,
    lambdas: &StageLambdas,
    damping: f64,
    data_scale: f64,
    step_limit: StepLimit,
) -> BlockStep {
    let n = block.len();
    if n == 0 {
        return BlockStep::Solved(0.0);
    }
    let lambda = block_lambda(block, lambdas);
    let (a, rhs) = block_system(
        layout,
        block,
        penalty,
        prior_gradient,
        prior_curvature,
        params,
        lambda,
        damping,
        data_scale,
        step_limit,
    );
    let damping_diag: Vec<f64> = block
        .full_diagonal
        .iter()
        .map(|value| damping * value.max(1e-12))
        .collect();
    if block.kind == BlockKind::Nuisance && solve_nuisance_schur(layout, block, &a, &rhs, step) {
        let mut delta: Vec<f64> = block.params.iter().map(|global| step[*global]).collect();
        if step_limit == StepLimit::PerBlock {
            clamp_block_step(step, &block.params, STEP_RADIUS);
            delta = block.params.iter().map(|global| step[*global]).collect();
        }
        return BlockStep::Solved(predicted_reduction(&a, &rhs, &delta, &damping_diag));
    }
    let mut delta = rhs.clone();
    let mut factor = a.clone();
    if !factor_in_place(&mut factor, n) {
        return BlockStep::Failed;
    }
    solve_in_place(&factor, n, &mut delta);
    if step_limit == StepLimit::PerBlock {
        clamp_values(&mut delta, STEP_RADIUS);
    }
    for i in 0..n {
        step[block.params[i]] = delta[i];
    }
    BlockStep::Solved(predicted_reduction(&a, &rhs, &delta, &damping_diag))
}

#[allow(clippy::too_many_arguments)]
fn block_system(
    layout: &Layout,
    block: &BlockAcc,
    penalty: &[f64],
    prior_gradient: &[f64],
    prior_curvature: &[f64],
    params: &Params,
    lambda: f64,
    damping: f64,
    data_scale: f64,
    step_limit: StepLimit,
) -> (Vec<f64>, Vec<f64>) {
    let n = block.len();
    let mut a: Vec<f64> = block
        .hessian
        .iter()
        .map(|value| value * data_scale)
        .collect();
    for entry in 0..n * n {
        a[entry] += lambda * penalty[entry];
    }
    let diagonal = data_diagonal(block, data_scale, step_limit);
    debug_assert_eq!(block.full_diagonal.len(), n);
    for i in 0..n {
        a[i * n + i] = diagonal[i]
            + lambda * penalty[i * n + i]
            + damping * block.full_diagonal[i].max(1e-12)
            + prior_curvature[i];
    }
    let mut rhs: Vec<f64> = block.gradient.iter().map(|value| -value).collect();
    for i in 0..n {
        let mut gradient = 0.0;
        for j in 0..n {
            gradient += penalty[i * n + j] * params.theta[block.params[j]];
        }
        rhs[i] -= lambda * gradient + prior_gradient[i];
    }
    let identity = identity_matrix(layout, block);
    let identity_slope = identity_gradient(layout, block, &params.theta);
    for entry in 0..n * n {
        a[entry] += identity[entry];
    }
    for i in 0..n {
        rhs[i] -= identity_slope[i];
    }
    for (i, &global) in block.params.iter().enumerate() {
        if layout
            .bound(global)
            .is_some_and(|bound| bound.binds(params.theta[global], -rhs[i]))
        {
            for j in 0..n {
                a[i * n + j] = 0.0;
                a[j * n + i] = 0.0;
            }
            a[i * n + i] = 1.0;
            rhs[i] = 0.0;
        }
    }
    (a, rhs)
}

/// Eliminate each image's independent nuisance block, leaving one small dense solve
/// for the shared mode offsets and clip.
fn solve_nuisance_schur(
    layout: &Layout,
    block: &BlockAcc,
    a: &[f64],
    rhs: &[f64],
    step: &mut [f64],
) -> bool {
    let n = block.len();
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut global: Vec<usize> = Vec::new();
    for (local, global_index) in block.params.iter().enumerate() {
        if layout.images.contains(global_index) {
            let image = (global_index - layout.images.start) / NUISANCE_PER_IMAGE;
            match groups.last_mut() {
                Some((owner, entries)) if *owner == image => entries.push(local),
                _ => groups.push((image, vec![local])),
            }
        } else {
            global.push(local);
        }
    }
    if groups.is_empty() {
        return false;
    }
    let mut owner: Vec<Option<usize>> = vec![None; n];
    for (group, (_, entries)) in groups.iter().enumerate() {
        for &entry in entries {
            owner[entry] = Some(group);
        }
    }
    for (i, first) in owner.iter().enumerate() {
        if first.is_none() {
            continue;
        }
        for (j, second) in owner.iter().enumerate() {
            if second.is_none() || first == second {
                continue;
            }
            if a[i * n + j] != 0.0 {
                return false;
            }
        }
    }
    let g = global.len();
    if g == 0 {
        return false;
    }
    let mut schur = vec![0.0_f64; g * g];
    let mut target = vec![0.0_f64; g];
    for (row, &i) in global.iter().enumerate() {
        target[row] = rhs[i];
        for (column, &j) in global.iter().enumerate() {
            schur[row * g + column] = a[i * n + j];
        }
    }
    let mut solved_groups: Vec<Vec<f64>> = Vec::with_capacity(groups.len());
    let mut couplings: Vec<Vec<f64>> = Vec::with_capacity(groups.len());
    for (_, entries) in &groups {
        let m = entries.len();
        let mut factor = vec![0.0_f64; m * m];
        for (row, &i) in entries.iter().enumerate() {
            for (column, &j) in entries.iter().enumerate() {
                factor[row * m + column] = a[i * n + j];
            }
        }
        if !factor_in_place(&mut factor, m) {
            return false;
        }
        let mut solved_rhs = vec![0.0_f64; m];
        for (row, &i) in entries.iter().enumerate() {
            solved_rhs[row] = rhs[i];
        }
        solve_in_place(&factor, m, &mut solved_rhs);
        let mut coupling = vec![0.0_f64; m * g];
        for (column, &j) in global.iter().enumerate() {
            for (row, &i) in entries.iter().enumerate() {
                coupling[row * g + column] = a[i * n + j];
            }
            let mut column_values = vec![0.0_f64; m];
            for row in 0..m {
                column_values[row] = coupling[row * g + column];
            }
            solve_in_place(&factor, m, &mut column_values);
            for row in 0..m {
                coupling[row * g + column] = column_values[row];
            }
        }
        for (r, &i) in entries.iter().enumerate() {
            for column in 0..g {
                target[column] -= a[i * n + global[column]] * solved_rhs[r];
            }
        }
        for (row, &i) in entries.iter().enumerate() {
            for left in 0..g {
                for right in 0..g {
                    schur[left * g + right] -= a[i * n + global[left]] * coupling[row * g + right];
                }
            }
        }
        solved_groups.push(solved_rhs);
        couplings.push(coupling);
    }
    let mut x0 = target;
    if !factor_in_place(&mut schur, g) {
        return false;
    }
    solve_in_place(&schur, g, &mut x0);
    for (index, &i) in global.iter().enumerate() {
        step[block.params[i]] = x0[index];
    }
    for (entry_index, (_, entries)) in groups.iter().enumerate() {
        let m = entries.len();
        let solved = &solved_groups[entry_index];
        let coupling = &couplings[entry_index];
        for row in 0..m {
            let mut value = solved[row];
            for column in 0..g {
                value -= coupling[row * g + column] * x0[column];
            }
            step[block.params[entries[row]]] = value;
        }
    }
    true
}

fn data_diagonal(block: &BlockAcc, data_scale: f64, step_limit: StepLimit) -> Vec<f64> {
    let n = block.len();
    if step_limit == StepLimit::PerBlock && block.full_diagonal.len() == n {
        return block.full_diagonal.clone();
    }
    (0..n)
        .map(|index| block.hessian[index * n + index] * data_scale)
        .collect()
}

fn clamp_values(values: &mut [f64], radius: f64) {
    let largest = values
        .iter()
        .filter(|value| value.is_finite())
        .fold(0.0_f64, |largest, value| largest.max(value.abs()));
    if largest > radius {
        let factor = radius / largest;
        for value in values {
            *value *= factor;
        }
    }
}

/// `-g·δ - 0.5 δᵀBδ` for the undamped model `B = A − damping·diag`.
fn predicted_reduction(a: &[f64], rhs: &[f64], delta: &[f64], damping_diag: &[f64]) -> f64 {
    let n = delta.len();
    let first: f64 = rhs.iter().zip(delta.iter()).map(|(r, d)| r * d).sum();
    let mut quadratic = 0.0_f64;
    for i in 0..n {
        let mut row = 0.0_f64;
        for j in 0..n {
            row += a[i * n + j] * delta[j];
        }
        quadratic += delta[i] * row;
    }
    let damped: f64 = (0..n).map(|i| damping_diag[i] * delta[i] * delta[i]).sum();
    first - 0.5 * (quadratic - damped)
}

fn clamp_block_step(step: &mut [f64], params: &[usize], radius: f64) {
    let largest = params
        .iter()
        .filter_map(|global| step.get(*global))
        .fold(0.0_f64, |largest, value| largest.max(value.abs()));
    if largest > radius {
        let factor = radius / largest;
        for global in params {
            if let Some(value) = step.get_mut(*global) {
                *value *= factor;
            }
        }
    }
}

fn apply_step(params: &mut Params, step: &[f64]) {
    let largest = step.iter().fold(0.0_f64, |acc, value| {
        if value.is_finite() {
            acc.max(value.abs())
        } else {
            acc
        }
    });
    let factor = if largest > 2.0 { 2.0 / largest } else { 1.0 };
    for (index, value) in step.iter().enumerate() {
        if value.is_finite() {
            params.theta[index] += factor * value;
        }
    }
    params.layout.project(&mut params.theta);
}

#[cfg(test)]
fn apply_step_unclamped(params: &mut Params, step: &[f64]) {
    for (index, value) in step.iter().enumerate() {
        if value.is_finite() {
            params.theta[index] += value;
        }
    }
}

/// Derivative of the penalized objective in `log sigma` for one contributor.
fn sigma_derivative(t: f64, pairs: &[SigmaSample], prior: (f64, f64), nu: f64) -> f64 {
    let (a, b) = prior;
    let mut derivative = 2.0 * a - 2.0 * b * libm::exp(-2.0 * t);
    for sample in pairs {
        derivative += sample.d_log_sigma(t, nu);
    }
    derivative
}

/// Bracket of the monotone `log sigma` root; `None` when an endpoint derivative is non-finite or the root lies outside the search interval.
fn sigma_bracket(pairs: &[SigmaSample], prior: (f64, f64), nu: f64) -> Option<(f64, f64)> {
    let low_endpoint = sigma_derivative(-SIGMA_RANGE, pairs, prior, nu);
    let high_endpoint = sigma_derivative(SIGMA_RANGE, pairs, prior, nu);
    if !(low_endpoint.is_finite() && high_endpoint.is_finite())
        || low_endpoint > 0.0
        || high_endpoint < 0.0
    {
        return None;
    }
    let mut low = -SIGMA_RANGE;
    let mut high = SIGMA_RANGE;
    for _ in 0..SIGMA_BRACKET_STEPS {
        let mid = 0.5 * (low + high);
        if sigma_derivative(mid, pairs, prior, nu) > 0.0 {
            high = mid;
        } else {
            low = mid;
        }
    }
    Some((low, high))
}

/// `2λ·P` entries over the Look coefficients for one family, in local layout indices.
pub(crate) fn look_penalty_entries(
    layout: &Layout,
    lambdas: &StageLambdas,
) -> Vec<(usize, usize, f64)> {
    let mut entries = Vec::new();
    let kinds = [
        BlockKind::Tone,
        BlockKind::Tint,
        BlockKind::G,
        BlockKind::R,
        BlockKind::Lambda,
    ];
    for kind in kinds {
        let penalty = penalty_for(kind);
        let params: Vec<usize> = match kind {
            BlockKind::Tone => {
                let mut out = vec![layout.tone_c0];
                out.extend(layout.tone_beta.clone());
                out
            }
            BlockKind::Tint => {
                let mut out: Vec<usize> = layout.tint_a.clone().collect();
                out.extend(layout.tint_b.clone());
                out
            }
            BlockKind::G => layout.g.clone().collect(),
            BlockKind::R => layout.r.clone().collect(),
            BlockKind::Lambda => layout.lambda.clone().collect(),
            _ => unreachable!(),
        };
        let lambda = lam(lambdas, kind);
        if lambda == 0.0 {
            continue;
        }
        let n = params.len();
        for row in 0..n {
            for column in 0..n {
                let value = 2.0 * lambda * penalty[row * n + column];
                if value != 0.0 {
                    entries.push((params[row], params[column], value));
                }
            }
        }
    }
    entries
}

/// `2λ·P` entries over one realization's response coefficients, in local response indices.
pub(crate) fn response_penalty_entries(
    problem: &Problem,
    lambdas: &StageLambdas,
) -> Vec<(usize, usize, f64)> {
    let n = problem.parameter_ids.len();
    if n == 0 {
        return Vec::new();
    }
    let dense = response_penalty_all(problem, lambdas, n);
    let mut entries = Vec::new();
    for row in 0..n {
        for column in 0..n {
            let value = 2.0 * dense[row * n + column];
            if value != 0.0 {
                entries.push((row, column, value));
            }
        }
    }
    entries
}

/// Residual smoothness entries `2λ·P` over the free residual coordinates, and the diagonal
/// of the same stencil. Free coordinates are local residual indices.
pub(crate) fn residual_prior_entries(
    free: &[bool],
    ridge: f64,
) -> (Vec<(usize, usize, f64)>, Vec<f64>) {
    let diagonal = residual_penalty_diagonal();
    let mut entries = Vec::new();
    let mut free_diagonal = vec![0.0_f64; diagonal.len()];
    for local in 0..RESIDUAL_COEFS {
        if !free.get(local).copied().unwrap_or(false) {
            continue;
        }
        free_diagonal[local] = ridge * diagonal[local];
        entries.push((local, local, ridge * diagonal[local]));
        let node = local / 3;
        let channel = local % 3;
        for axis in 0..3 {
            let (before, after) = neighbours(node, axis);
            for neighbour in [before, after].into_iter().flatten() {
                let other = neighbour * 3 + channel;
                if free.get(other).copied().unwrap_or(false) {
                    entries.push((local, other, -ridge));
                }
            }
        }
    }
    (entries, free_diagonal)
}

/// Identity-prior weight and mean of a Look coefficient.
pub(crate) fn look_identity_diagonal(layout: &Layout, local: usize) -> (f64, f64) {
    (
        identity_precision(layout, local),
        layout.identity_mean(local),
    )
}

fn update_sigma(problem: &Problem, params: &mut Params, pass: &PassOutput, options: &FitOptions) {
    let nu = problem.nu;
    for index in 0..problem.contributors.len() {
        let pairs = &pass.contributor_pairs[index];
        let Some((low, high)) = sigma_bracket(pairs, options.sigma_prior, nu) else {
            continue;
        };
        params.theta[params.layout.sigma_of(index)] = 0.5 * (low + high);
    }
}

fn add_residual_support(sample: &ResidualSample, support: &mut [f64]) {
    if sample.censored {
        return;
    }
    for (m, node) in sample.nodes.iter().enumerate() {
        let weight = sample.weights[m];
        for channel in 0..3 {
            support[*node as usize * 3 + channel] += sample.alpha * weight * weight;
        }
    }
}

fn residual_support(samples: &[ResidualSample]) -> Vec<f64> {
    let mut support = vec![0.0_f64; RESIDUAL_COEFS];
    for sample in samples {
        add_residual_support(sample, &mut support);
    }
    support
}

/// Free and pinned residual-grid coordinates at one linearization.
#[derive(Clone)]
struct ResidualMask {
    free: Vec<bool>,
}

impl ResidualMask {
    fn from_support(support: &[f64]) -> Self {
        if support.is_empty() {
            return Self::empty();
        }
        let peak = support.iter().copied().fold(0.0_f64, f64::max);
        Self {
            free: support
                .iter()
                .map(|value| peak > 0.0 && *value >= 1e-4 * peak)
                .collect(),
        }
    }

    fn from_samples(samples: &[ResidualSample]) -> Self {
        Self::from_support(&residual_support(samples))
    }

    /// Borrow frozen support decisions; retaining passes derive them from their samples.
    fn from_pass(pass: &PassOutput) -> std::borrow::Cow<'_, Self> {
        ResidualSamples::from_pass(pass).mask()
    }

    fn empty() -> Self {
        Self {
            free: vec![false; RESIDUAL_COEFS],
        }
    }

    fn free(&self) -> &[bool] {
        &self.free
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.free.iter().filter(|value| **value).count()
    }

    /// Whether a coordinate outside the free mask is nonzero.
    fn has_pinned_value(&self, theta: &[f64]) -> bool {
        self.free
            .iter()
            .enumerate()
            .any(|(index, free)| !free && theta[index] != 0.0)
    }

    /// Nodes the data does not reach stay at zero (docs/02 §3.5).
    fn pin(&self, theta: &mut [f64]) {
        for (index, free) in self.free.iter().enumerate() {
            if !free {
                theta[index] = 0.0;
            }
        }
    }
}

/// Free residual coordinates in compact order with the `2λ·P` smoothness stencil over them.
struct ResidualSpace {
    /// Compact local index of each global residual coordinate; `u32::MAX` when pinned.
    local_of: Vec<u32>,
    /// Global residual coordinate of each compact local coordinate.
    globals: Vec<usize>,
    /// `(row, column, 2λ·P entry)` over compact coordinates.
    penalty: Vec<(u32, u32, f64)>,
    /// Smoothness penalty diagonal, full.
    diagonal: Vec<f64>,
}

impl ResidualSpace {
    fn new(mask: &ResidualMask, ridge: f64) -> Self {
        let diagonal = residual_penalty_diagonal();
        let mut local_of = vec![u32::MAX; RESIDUAL_COEFS];
        let mut globals = Vec::new();
        for local in 0..RESIDUAL_COEFS {
            if mask.free()[local] {
                local_of[local] = globals.len() as u32;
                globals.push(local);
            }
        }
        let mut penalty = Vec::with_capacity(7 * globals.len());
        for (row, &local) in globals.iter().enumerate() {
            let row = row as u32;
            penalty.push((row, row, ridge * diagonal[local]));
            let node = local / 3;
            let channel = local % 3;
            for axis in 0..3 {
                let (before, after) = neighbours(node, axis);
                for neighbour in [before, after].into_iter().flatten() {
                    let other = neighbour * 3 + channel;
                    let other_local = local_of[other];
                    if other_local != u32::MAX {
                        penalty.push((row, other_local, -ridge));
                    }
                }
            }
        }
        Self {
            local_of,
            globals,
            penalty,
            diagonal,
        }
    }

    fn len(&self) -> usize {
        self.globals.len()
    }

    /// Data curvature, `2λ·P` and the identity prior over the compact block. A
    /// failed source poisons the whole product with NaNs.
    fn apply(
        &self,
        residuals: &ResidualSamples<'_>,
        v: &[f64],
        out: &mut [f64],
        hessian_scale: f64,
        identity: f64,
    ) -> bool {
        out.fill(0.0);
        let complete = residual_data_accumulate(
            residuals,
            v,
            out,
            hessian_scale,
            |global| {
                let local = self.local_of[global];
                (local != u32::MAX).then_some(local as usize)
            },
            |sample| &sample.penalty_curvature,
        );
        if !complete {
            out.fill(f64::NAN);
            return false;
        }
        for &(row, column, value) in &self.penalty {
            out[row as usize] += value * v[column as usize];
        }
        for (slot, value) in out.iter_mut().enumerate() {
            *value += identity * v[slot];
        }
        true
    }
}

/// State of the conditional `log sigma` optimization at one linearization.
enum SigmaState {
    Settled,
    Refresh,
    Unresolved(CertificateTermination),
}

/// Checks that every stored `log sigma` lies in the bracket of its fresh root.
fn conditional_sigma_state(
    problem: &Problem,
    params: &mut Params,
    pass: &PassOutput,
    options: &FitOptions,
) -> SigmaState {
    if problem.sigma_frozen {
        return SigmaState::Settled;
    }
    let nu = problem.nu;
    let prior = options.sigma_prior;
    let bracket_width = 2.0 * SIGMA_RANGE / (1u64 << SIGMA_BRACKET_STEPS) as f64;
    let mut brackets: Vec<(f64, f64)> = Vec::with_capacity(problem.contributors.len());
    let mut refresh = false;
    for index in 0..problem.contributors.len() {
        let Some(bracket) = sigma_bracket(&pass.contributor_pairs[index], prior, nu) else {
            return SigmaState::Unresolved(CertificateTermination::SigmaUnbracketed);
        };
        let (low, high) = bracket;
        let stored = params.theta[params.layout.sigma_of(index)];
        if !stored.is_finite() {
            return SigmaState::Unresolved(CertificateTermination::Nonfinite);
        }
        let guard = 2.0 * bracket_width + 4.0 * f64::EPSILON * stored.abs().max(1.0);
        if stored < low - guard || stored > high + guard {
            refresh = true;
        }
        brackets.push(bracket);
    }
    if !refresh {
        return SigmaState::Settled;
    }
    for (index, (low, high)) in brackets.into_iter().enumerate() {
        params.theta[params.layout.sigma_of(index)] = 0.5 * (low + high);
    }
    SigmaState::Refresh
}

#[allow(clippy::too_many_arguments)]
fn recertify_native(
    problem: &Problem,
    params: &mut Params,
    options: &FitOptions,
    lambdas: &StageLambdas,
    rows: HessianRows,
    evaluations: &mut usize,
    sample_evaluations: &mut SampleEvaluations,
    warm: &mut Option<Vec<f64>>,
    operator_rows: &mut usize,
    mask: &ResidualMask,
    mut workspace: Option<&mut FoldWorkspace>,
) -> StationarityReport {
    let report =
        |certificate: StationarityCertificate, work: Option<CertificateWork>| StationarityReport {
            origin: CertificateOrigin::PostFitRecertification,
            certificate,
            work,
            bounds: None,
        };
    let layout = problem.layout.clone();
    ToneIncrements::new(problem).project(&mut params.theta);
    let roles = prior_roles(problem, &layout);
    let (_, mut blocks, penalties) = stage_blocks_with_workspace(
        &STAGES[4],
        problem,
        options,
        HessianBanks::Metric,
        workspace.as_deref_mut(),
    );
    let result = (|| {
        let samples = problem.samples.len();
        for _ in 0..3 {
            if sample_evaluations.get() as f64 + samples as f64 > options.sweep_budget {
                return report(
                    StationarityCertificate::Unresolved {
                        termination: CertificateTermination::WorkLimit,
                    },
                    None,
                );
            }
            for block in &mut blocks {
                block.reset();
            }
            let pass = problem.pass_with_rows(
                params,
                ActiveColumns::ALL,
                &mut blocks,
                false,
                false,
                false,
                IntentFilter::NativeOnly,
                true,
                matches!(rows, HessianRows::All),
            );
            *evaluations += 1;
            *sample_evaluations += samples;
            *operator_rows = pass.hessian_rows;
            if pass.infeasible || !pass.cost.is_finite() {
                return report(
                    StationarityCertificate::Unresolved {
                        termination: CertificateTermination::InvalidObjective,
                    },
                    None,
                );
            }
            let data_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
            match conditional_sigma_state(problem, params, &pass, options) {
                SigmaState::Settled => {}
                SigmaState::Refresh => continue,
                SigmaState::Unresolved(termination) => {
                    return report(StationarityCertificate::Unresolved { termination }, None);
                }
            }
            let certificate = stationarity_bound(
                &layout,
                problem,
                params,
                options,
                &blocks,
                &penalties,
                lambdas,
                &roles,
                &pass,
                data_scale,
                warm,
                mask,
                CertificateOrigin::PostFitRecertification,
            );
            return certificate;
        }
        report(
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::WorkLimit,
            },
            None,
        )
    })();
    if let Some(workspace) = workspace {
        workspace.recycle(blocks);
    }
    result
}

pub(crate) fn residual_penalty_diagonal() -> Vec<f64> {
    let mut diagonal = vec![0.0_f64; RESIDUAL_COEFS];
    for node in 0..RESIDUAL_NODES {
        let mut degree = 0.0;
        for axis in 0..3 {
            let (before, after) = neighbours(node, axis);
            degree += if before.is_some() { 1.0 } else { 0.0 };
            degree += if after.is_some() { 1.0 } else { 0.0 };
        }
        for channel in 0..3 {
            diagonal[node * 3 + channel] = degree + 0.01;
        }
    }
    diagonal
}

fn neighbours(node: usize, axis: usize) -> (Option<usize>, Option<usize>) {
    let stride = match axis {
        0 => RESIDUAL_GRID * RESIDUAL_GRID,
        1 => RESIDUAL_GRID,
        _ => 1,
    };
    let coordinate = match axis {
        0 => node / (RESIDUAL_GRID * RESIDUAL_GRID),
        1 => (node / RESIDUAL_GRID) % RESIDUAL_GRID,
        _ => node % RESIDUAL_GRID,
    };
    let before = if coordinate > 0 {
        Some(node - stride)
    } else {
        None
    };
    let after = if coordinate + 1 < RESIDUAL_GRID {
        Some(node + stride)
    } else {
        None
    };
    (before, after)
}

fn laplacian_at(values: &[f64], index: usize, penalty_diagonal: &[f64]) -> f64 {
    let node = index / 3;
    let channel = index % 3;
    let mut value = penalty_diagonal[index] * values[index];
    for axis in 0..3 {
        let (before, after) = neighbours(node, axis);
        if let Some(neighbour) = before {
            value -= values[neighbour * 3 + channel];
        }
        if let Some(neighbour) = after {
            value -= values[neighbour * 3 + channel];
        }
    }
    value
}

/// The residual sum of squares excludes the domain barrier.
fn residual_gradient(residuals: &ResidualSamples<'_>) -> Option<(Vec<f64>, f64)> {
    let mut rhs = vec![0.0_f64; RESIDUAL_COEFS];
    let mut rss = 0.0;
    let complete = residuals.visit(&mut |sample| {
        let squared = sample.residual[0] * sample.residual[0]
            + sample.residual[1] * sample.residual[1]
            + sample.residual[2] * sample.residual[2];
        rss += sample.alpha * squared;
        for (m, node) in sample.nodes.iter().enumerate() {
            let weight = sample.weights[m];
            for channel in 0..3 {
                let mut gradient = 0.0;
                for row in 0..3 {
                    gradient += sample.clip.0[row][channel] * sample.residual[row];
                }
                rhs[*node as usize * 3 + channel] -=
                    weight * (sample.alpha * gradient + sample.penalty_gradient[channel]);
            }
        }
        true
    });
    complete.then_some((rhs, rss))
}

/// Residual smoothness and identity energy matching the residual step's ridge and identity.
fn residual_cost(layout: &Layout, theta: &[f64], lambda: f64) -> f64 {
    let residual = &theta[layout.residual.clone()];
    let smoothness = 2.0 * lambda * residual_penalty_value(residual);
    let identity = 0.5
        * identity_weight(BlockKind::Residual)
        * residual.iter().map(|value| value * value).sum::<f64>();
    smoothness + identity
}

fn residual_penalty_value(theta: &[f64]) -> f64 {
    let diagonal = residual_penalty_diagonal();
    let mut value = 0.0;
    for index in 0..RESIDUAL_COEFS {
        if theta[index] != 0.0 {
            value += theta[index] * laplacian_at(theta, index, &diagonal);
        }
    }
    0.5 * value
}

fn residual_diagonal(samples: &[ResidualSample]) -> Vec<f64> {
    let mut diagonal = vec![0.0_f64; RESIDUAL_COEFS];
    for sample in samples {
        add_residual_diagonal(sample, &mut diagonal);
    }
    diagonal
}

fn add_residual_diagonal(sample: &ResidualSample, diagonal: &mut [f64]) {
    for (m, node) in sample.nodes.iter().enumerate() {
        let weight = sample.weights[m];
        if weight == 0.0 {
            continue;
        }
        for channel in 0..3 {
            let mut sum = 0.0;
            for row in 0..3 {
                sum += sample.clip.0[row][channel] * sample.clip.0[row][channel];
            }
            diagonal[*node as usize * 3 + channel] +=
                weight * weight * (sample.alpha * sum + sample.penalty_gn[channel][channel]);
        }
    }
}

/// Residual data curvature `B_data v` over the coordinates selected by `local`, where `local`
/// maps a global residual coordinate to its index in `v`/`product`. Returns `false` without
/// finishing the product when the source fails.
fn residual_data_accumulate<F, P>(
    residuals: &ResidualSamples<'_>,
    v: &[f64],
    product: &mut [f64],
    hessian_scale: f64,
    local: F,
    penalty: P,
) -> bool
where
    F: Fn(usize) -> Option<usize>,
    P: Fn(&ResidualSample) -> &[[f64; 3]; 3],
{
    residuals.visit(&mut |sample| {
        residual_sample_accumulate(sample, v, product, hessian_scale, &local, &penalty);
        true
    })
}

fn residual_sample_accumulate<F, P>(
    sample: &ResidualSample,
    v: &[f64],
    product: &mut [f64],
    hessian_scale: f64,
    local: &F,
    penalty: &P,
) where
    F: Fn(usize) -> Option<usize>,
    P: Fn(&ResidualSample) -> &[[f64; 3]; 3],
{
    let mut y = [0.0_f64; 3];
    let mut residual_projection = [0.0_f64; 3];
    for (m, node) in sample.nodes.iter().enumerate() {
        let weight = sample.weights[m];
        for channel in 0..3 {
            let Some(index) = local(*node as usize * 3 + channel) else {
                continue;
            };
            let value = v[index];
            residual_projection[channel] += weight * value;
            for (row, slot) in y.iter_mut().enumerate() {
                *slot += sample.clip.0[row][channel] * weight * value;
            }
        }
    }
    let mut penalty_projection = [0.0_f64; 3];
    for (row, total) in penalty_projection.iter_mut().enumerate() {
        for (column, value) in residual_projection.iter().enumerate() {
            *total += penalty(sample)[row][column] * value;
        }
    }
    for (m, node) in sample.nodes.iter().enumerate() {
        let weight = hessian_scale * sample.weights[m];
        for channel in 0..3 {
            let Some(index) = local(*node as usize * 3 + channel) else {
                continue;
            };
            let mut gradient = 0.0;
            for (row, value) in y.iter().enumerate() {
                gradient += sample.clip.0[row][channel] * value;
            }
            product[index] += weight * (sample.alpha * gradient + penalty_projection[channel]);
        }
    }
}

#[cfg(all(test, feature = "synth"))]
fn residual_undamped_accumulate(
    residuals: &ResidualSamples<'_>,
    v: &[f64],
    product: &mut [f64],
    penalty_diagonal: &[f64],
    ridge: f64,
    identity: f64,
    hessian_scale: f64,
) {
    if !residual_data_accumulate(residuals, v, product, hessian_scale, Some, |sample| {
        &sample.penalty_curvature
    }) {
        product.fill(f64::NAN);
        return;
    }
    for index in 0..RESIDUAL_COEFS {
        product[index] += ridge * laplacian_at(v, index, penalty_diagonal);
        product[index] += identity * v[index];
    }
}

#[cfg(all(test, feature = "synth"))]
fn residual_undamped_apply(
    residuals: &ResidualSamples<'_>,
    v: &[f64],
    product: &mut [f64],
    penalty_diagonal: &[f64],
    ridge: f64,
    identity: f64,
    hessian_scale: f64,
) {
    product.fill(0.0);
    residual_undamped_accumulate(
        residuals,
        v,
        product,
        penalty_diagonal,
        ridge,
        identity,
        hessian_scale,
    );
}

fn residual_step(
    pass: &PassOutput,
    theta: &[f64],
    lambda: f64,
    damping: f64,
    hessian_scale: f64,
    step_limit: StepLimit,
    mask: &ResidualMask,
) -> Vec<f64> {
    // The objective is `lambda * theta' P theta`, so the ridge matrix is 2 * lambda * P.
    let ridge = 2.0 * lambda;
    let identity = identity_weight(BlockKind::Residual);
    let space = ResidualSpace::new(mask, ridge);
    let dim = space.len();
    let residuals = ResidualSamples::from_pass(pass);
    let data = residuals.diagonal();
    let mut data_diagonal = vec![0.0_f64; dim];
    let mut diagonal = vec![0.0_f64; dim];
    let mut rhs = vec![0.0_f64; dim];
    for (compact, &local) in space.globals.iter().enumerate() {
        let base = (data[local] * hessian_scale).max(1e-9);
        data_diagonal[compact] = base;
        diagonal[compact] = base + ridge * space.diagonal[local] + damping * base + identity;
        rhs[compact] = pass.residual_gradient[local]
            - ridge * laplacian_at(theta, local, &space.diagonal)
            - identity * theta[local];
    }
    let mut solution = vec![0.0_f64; dim];
    let failed = std::cell::Cell::new(false);
    crate::solve::conjugate_gradient(
        dim,
        |v, product| {
            if !space.apply(&residuals, v, product, hessian_scale, identity) {
                failed.set(true);
            }
            for index in 0..dim {
                product[index] += damping * data_diagonal[index] * v[index];
            }
        },
        &diagonal,
        &rhs,
        &mut solution,
        40,
        1e-6,
    );
    if failed.get() {
        return vec![f64::NAN; RESIDUAL_COEFS];
    }
    if step_limit == StepLimit::PerBlock {
        clamp_values(&mut solution, STEP_RADIUS);
    }
    let mut full = vec![0.0_f64; RESIDUAL_COEFS];
    for (compact, &local) in space.globals.iter().enumerate() {
        full[local] = solution[compact];
    }
    full
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn acceptance_is_sign_safe() {
        assert!(accepted(-46_079.824, -46_079.824));
        assert!(accepted(-100.0, -100.000_001));
        assert!(!accepted(-100.0, -99.0));
        assert!(accepted(100.0, 100.0));
        assert!(!accepted(100.0, 100.1));
        assert!(!accepted(100.0, f64::NAN));
        assert!(!accepted(100.0, f64::INFINITY));
    }

    #[test]
    fn frozen_recert_fails_closed_when_pinning_would_move_theta() {
        let mask = ResidualMask {
            free: vec![true, false],
        };
        let theta = vec![0.0, 1.0];
        assert!(pinned_residual_blocks(&mask, &theta, true));
        assert!(!pinned_residual_blocks(&mask, &theta, false));
        assert_eq!(theta[1], 1.0, "fail-closed path mutated theta");
    }

    #[test]
    fn decrement_is_invariant_to_coordinate_units() {
        let energy = undamped_decrement(vec![4.0], &[2.0]);
        let rescaled = undamped_decrement(vec![4.0 * 57.3 * 57.3], &[2.0 * 57.3]);
        assert!((energy - 0.5).abs() < 1e-12);
        assert!((energy - rescaled).abs() < 1e-12);
        assert!(undamped_decrement(vec![0.0], &[2.0]).is_infinite());
    }

    #[cfg(feature = "synth")]
    #[test]
    fn tiny_damped_steps_do_not_certify_stationarity() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 16,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions::default();
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let mut params = initial_params(&problem, &options);
        params.theta[layout.tone_c0] = layout.identity_mean(layout.tone_c0);

        let mut block = BlockAcc::new(BlockKind::Tone, vec![layout.tone_c0], layout.total);
        block.hessian[0] = 4.0;
        block.full_diagonal[0] = 4.0;
        block.gradient[0] = 2.0;
        let penalty = vec![0.0];
        let roles = prior_roles(&problem, layout);
        let (prior_gradient, prior_curvature) =
            prior_terms(&problem, &roles, &params, &options, &block);
        let mut step = vec![0.0; layout.total];
        solve_block(
            layout,
            &block,
            &mut step,
            &penalty,
            &prior_gradient,
            &prior_curvature,
            &params,
            &options.initial_lambdas,
            1e12,
            1.0,
            StepLimit::PerBlock,
        );
        assert!(step[layout.tone_c0].abs() < 1e-9);
        let pass = problem.pass(
            &params,
            ActiveColumns::ALL,
            &mut [],
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        let report = stationarity_bound(
            layout,
            &problem,
            &params,
            &options,
            &[block],
            &[penalty],
            &options.initial_lambdas,
            &roles,
            &pass,
            1.0,
            &mut None,
            &ResidualMask::empty(),
            CertificateOrigin::FinalStage,
        );
        assert!(converged(&[100.0; 5]));
        assert!(!report.certificate.is_certified_stationary());
    }

    #[cfg(feature = "synth")]
    #[test]
    fn coupled_curvature_retains_cross_layer_products() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 16,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions::default();
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let mut params = initial_params(&problem, &options);
        let globals = [layout.tone_c0, layout.tint_a.start];
        let mut blocks = [
            BlockAcc::new(BlockKind::Tone, vec![globals[0]], layout.total),
            BlockAcc::new(BlockKind::Tint, vec![globals[1]], layout.total),
        ];
        for (i, block) in blocks.iter_mut().enumerate() {
            // The identity prior is centered on the colorimetric tone mean (docs/02 §4.1).
            // Start at that center so the prior gradient is zero and the fabricated
            // gradient alone drives the right-hand side.
            params.theta[globals[i]] = layout.identity_mean(globals[i]);
            let derivative = (i + 2) as f64;
            block.hessian[0] = derivative * derivative;
            block.full_diagonal[0] = derivative * derivative;
            block.gradient[0] = -derivative;
        }
        let mut pass = problem.pass(
            &params,
            ActiveColumns::ALL,
            &mut [],
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        pass.coupled_rows = vec![crate::problem::HessianRow {
            columns: vec![
                (globals[0] as u32, [2.0, 0.0, 0.0]),
                (globals[1] as u32, [3.0, 0.0, 0.0]),
            ],
            weight: 1.0,
            observed: crate::observation::PositiveObserved::IDENTITY,
            robust_terms: vec![0.0, 0.0],
            robust: 0.0,
            axis_terms: vec![[0.0; DOMAIN_AXES]; 2],
            penalty: [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            penalty_gn: [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            curvature: None,
            residual_columns: Vec::new(),
            layers: vec![None; 2],
            layer_weights: vec![[0.0; 4]; 2],
            layer_slopes: vec![0.0; 2],
            motion: [0.0; 3],
            tint: [0.0; 4],
            second: Box::new([0.0; 81]),
        }];
        let model = JointModel::new(
            layout,
            &problem,
            &params,
            &options,
            &blocks,
            &[vec![0.0], vec![0.0]],
            &options.initial_lambdas,
            &prior_roles(&problem, layout),
            &pass,
            1.0,
            true,
            false,
            &ResidualMask::empty(),
        )
        .expect("positive definite curvature");
        let solve = JointSolve::new(&model, 0.0).expect("factorization");
        let solution = solve
            .solve(&model, 1e-12, None, None)
            .expect("resolved joint solve");
        // Data curvature 4 plus the tone prior's 1/8².
        let tone = 4.0 + 1.0 / 64.0;
        assert!((tone * solution.delta[0] + 6.0 * solution.delta[1] - 2.0).abs() < 1e-10);
        assert!((6.0 * solution.delta[0] + 9.25 * solution.delta[1] - 3.0).abs() < 1e-10);
        assert!(solution.prediction > STATIONARY_DECREMENT_NATS);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn positive_operator_includes_the_gn_domain_penalty() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 2,
            samples_per_image: 16,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            fit_residual: false,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let params = initial_params(&problem, &options);
        let roles = prior_roles(&problem, layout);
        let lambdas = StageLambdas::default();
        let mut blocks = super::schur_tests::joint_blocks(&problem, false);
        let penalties: Vec<Vec<f64>> = blocks
            .iter()
            .map(|block| block_penalty(&problem, block))
            .collect();
        let mut pass = problem.pass_with_retained_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            true,
            true,
        );
        let mut penalty_gn = [[0.0_f64; DOMAIN_AXES]; DOMAIN_AXES];
        penalty_gn[0][0] = 1.0;
        penalty_gn[0][1] = 0.5;
        penalty_gn[1][0] = 0.5;
        penalty_gn[1][1] = 1.0;
        pass.coupled_rows = vec![crate::problem::HessianRow {
            columns: vec![
                (layout.tone_c0 as u32, [2.0, 0.0, 0.0]),
                (layout.tint_a.start as u32, [3.0, 0.0, 0.0]),
            ],
            weight: 1.0,
            observed: crate::observation::PositiveObserved::IDENTITY,
            robust_terms: vec![0.0, 0.0],
            robust: 0.0,
            axis_terms: vec![
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
            ],
            penalty: [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            penalty_gn,
            curvature: None,
            residual_columns: Vec::new(),
            layers: vec![None; 2],
            layer_weights: vec![[0.0; 4]; 2],
            layer_slopes: vec![0.0; 2],
            motion: [0.0; 3],
            tint: [0.0; 4],
            second: Box::new([0.0; 81]),
        }];
        let model = JointModel::new(
            layout,
            &problem,
            &params,
            &options,
            &blocks,
            &penalties,
            &lambdas,
            &roles,
            &pass,
            1.0,
            false,
            false,
            &ResidualMask::empty(),
        )
        .expect("joint model");
        let (a, _, globals, local) = super::schur_tests::dense_joint_matrix(
            layout, &problem, &params, &options, &blocks, &penalties, &lambdas, &roles, &pass, 0.0,
            false,
        );
        let n = globals.len();
        let mut v = vec![0.0_f64; model.dim];
        let mut dense = vec![0.0_f64; n];
        for index in 0..model.dim {
            let value = ((index * 37 + 5) % 23) as f64 - 11.0;
            v[index] = value;
            dense[local[model.globals[index]]] = value;
        }
        let mut positive = vec![0.0_f64; model.dim];
        model.apply_positive(&v, &mut positive);
        let mut analytic = vec![0.0_f64; model.dim];
        model.apply_undamped_with(&v, &mut analytic, false);
        for index in 0..model.dim {
            let row = local[model.globals[index]];
            let mut sum = 0.0;
            for column in 0..n {
                sum += a[row * n + column] * dense[column];
            }
            assert!(
                (positive[index] - sum).abs() <= 1e-9 * sum.abs().max(1.0),
                "positive operator entry {index}: model {} dense {}",
                positive[index],
                sum
            );
        }
        let tone = model
            .globals
            .iter()
            .position(|global| *global == layout.tone_c0)
            .expect("tone global");
        assert!(
            (positive[tone] - analytic[tone]).abs() > 1e-6,
            "the positive operator dropped the domain penalty"
        );
    }

    #[test]
    fn identity_curvature_follows_each_layer() {
        let layout = Layout::with_response(1, 0, 1, 0);
        let block = BlockAcc::new(
            BlockKind::Tone,
            vec![
                layout.tone_c0,
                layout.tint_a.start,
                layout.g.start,
                layout.r.start,
                layout.lambda.start,
                layout.residual.start,
                layout.image(0).start,
                layout.clip,
            ],
            layout.total,
        );
        let curvature = identity_curvature(&layout, &block);
        assert_eq!(curvature[0], identity_weight(BlockKind::Tone));
        assert_eq!(curvature[1], identity_weight(BlockKind::Tint));
        assert_eq!(curvature[2], identity_weight(BlockKind::G));
        assert_eq!(curvature[3], identity_weight(BlockKind::R));
        assert_eq!(curvature[4], identity_weight(BlockKind::Lambda));
        assert_eq!(curvature[5], identity_weight(BlockKind::Residual));
        assert_eq!(curvature[6], 0.0);
        assert_eq!(curvature[7], 0.0);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn truth_parameters_leave_quantization_residuals() {
        let config = crate::synth::SynthConfig {
            seed: 21,
            images: 4,
            samples_per_image: 200,
            noise_ucs: 0.0,
            ..crate::synth::SynthConfig::default()
        };
        let data = crate::synth::dataset(&config);
        let problem =
            Problem::new_with(&data.images, None, &FitOptions::default()).expect("problem");
        let mut params = params_from_look(&problem, &data.truth);
        for index in 0..problem.images.len() {
            let range = problem.layout.image(index);
            let nuisance = data.nuisances[index];
            params.theta[range.start] = nuisance.exposure;
            params.theta[range.start + 1] = nuisance.wb_log_r;
            params.theta[range.start + 2] = nuisance.wb_log_b;
        }
        params.theta[problem.layout.clip] = crate::layout::clip_coordinate(data.clip_k);
        let mut blocks: Vec<BlockAcc> = Vec::new();
        let pass = problem.pass(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            true,
            false,
            false,
            IntentFilter::All,
        );
        let mut norms: Vec<f64> = pass
            .residuals
            .iter()
            .map(|residual| {
                (residual[0] * residual[0] + residual[1] * residual[1] + residual[2] * residual[2])
                    .sqrt()
            })
            .collect();
        norms.sort_by(f64::total_cmp);
        let median = norms[norms.len() / 2];
        let maximum = norms[norms.len() - 1];
        assert!(median < 1e-4, "median residual {median}");
        assert!(maximum < 1e-3, "maximum residual {maximum}");
    }

    #[test]
    fn identity_apply_is_diagonal() {
        let layout = Layout::with_response(0, 0, 0, 0);
        let block = BlockAcc::new(BlockKind::G, layout.g.clone().collect(), layout.total);
        let x = vec![1.0_f64; layout.total];
        let applied = identity_apply(&layout, &block, &x);
        for value in &applied {
            assert_eq!(*value, identity_weight(BlockKind::G));
        }
    }

    #[test]
    fn gcv_fixed_priors_resolve_the_exposure_mode_gauge() {
        // Rows for two image exposures plus their shared mode offset, and one tone coefficient.
        // The exposure/mode columns have the null vector [1, 1, -1, 0].
        let n = 4;
        let rows = [
            [1.0, 0.0, 1.0, 0.0],
            [0.0, 1.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 2.0],
        ];
        let mut hessian = vec![0.0_f64; n * n];
        for row in rows {
            for i in 0..n {
                for j in 0..n {
                    hessian[i * n + j] += row[i] * row[j];
                }
            }
        }
        let mut penalty = vec![0.0_f64; n * n];
        penalty[3 * n + 3] = 1.0;
        let gradient = vec![0.2, -0.2, 0.0, 0.3];
        let theta0 = vec![0.3, 0.4, 0.5, 0.2];
        let precision = 1.0 / (0.3 * 0.3);
        let fixed_curvature = vec![precision, precision, precision, 1.0];
        let fixed_gradient: Vec<f64> = fixed_curvature
            .iter()
            .zip(theta0.iter())
            .map(|(curvature, theta)| curvature * theta)
            .collect();
        let choice = select_lambda(
            &hessian,
            &fixed_curvature,
            &penalty,
            &gradient,
            &fixed_gradient,
            &theta0,
            0.5,
            n,
            100.0,
            4,
            7,
        );
        assert!(choice.lambda.is_finite() && choice.lambda > 0.0);
    }
}

#[cfg(test)]
mod schur_tests {
    use super::*;

    struct NuisanceSystem {
        layout: Layout,
        params: Params,
        block: BlockAcc,
        penalty: Vec<f64>,
        prior_gradient: Vec<f64>,
        prior_curvature: Vec<f64>,
        gradient: Vec<f64>,
    }

    fn nuisance_system(cross_image: f64) -> NuisanceSystem {
        let layout = Layout::new(3, 1, 0);
        let mut globals = Vec::new();
        for image in 0..3 {
            globals.extend(layout.image(image));
        }
        globals.push(layout.modes.start);
        globals.push(layout.clip);
        let n = globals.len();
        let mut hessian = vec![0.0_f64; n * n];
        for i in 0..n {
            hessian[i * n + i] = 40.0 + i as f64;
        }
        let mode_local = globals
            .iter()
            .position(|global| *global == layout.modes.start)
            .expect("mode offset is in the block");
        let clip_local = globals
            .iter()
            .position(|global| *global == layout.clip)
            .expect("clip parameter is in the block");
        for image in 0..3 {
            let base = image * 3;
            for a in 0..3 {
                for b in a + 1..3 {
                    let value = 0.05 * (a + b + image + 1) as f64;
                    hessian[(base + a) * n + base + b] = value;
                    hessian[(base + b) * n + base + a] = value;
                }
                for global in [mode_local, clip_local] {
                    let value = 0.12 * (a + 1) as f64 + 0.01 * image as f64;
                    hessian[(base + a) * n + global] = value;
                    hessian[global * n + base + a] = value;
                }
            }
        }
        hessian[mode_local * n + clip_local] = 0.2;
        hessian[clip_local * n + mode_local] = 0.2;
        hessian[3] += cross_image;
        hessian[3 * n] += cross_image;

        let mut params = Params::initial(layout.clone(), 0);
        for (index, global) in globals.iter().enumerate() {
            params.theta[*global] = 0.13 * index as f64 - 0.35;
        }
        let gradient: Vec<f64> = (0..n).map(|i| ((i * 7) % 5) as f64 * 0.1 - 0.2).collect();
        let penalty: Vec<f64> = (0..n * n)
            .map(|index| if index / n == index % n { 0.5 } else { 0.0 })
            .collect();
        let prior_curvature: Vec<f64> = (0..n).map(|i| 0.4 + 0.1 * i as f64).collect();
        let prior_gradient: Vec<f64> = (0..n).map(|i| ((i * 3) % 7) as f64 * 0.03 - 0.05).collect();
        let mut block = BlockAcc::new(BlockKind::Nuisance, globals, layout.total);
        block.full_diagonal = (0..n).map(|i| hessian[i * n + i]).collect();
        block.hessian = hessian;
        block.gradient = gradient.clone();
        NuisanceSystem {
            layout,
            params,
            block,
            penalty,
            prior_gradient,
            prior_curvature,
            gradient,
        }
    }

    fn dense_solution(system: &NuisanceSystem, lambda: f64) -> Vec<f64> {
        let mut block = BlockAcc::new(
            BlockKind::Tone,
            system.block.params.clone(),
            system.layout.total,
        );
        block.full_diagonal = system.block.full_diagonal.clone();
        block.hessian = system.block.hessian.clone();
        block.gradient = system.gradient.clone();
        let (mut a, rhs) = block_system(
            &system.layout,
            &block,
            &system.penalty,
            &system.prior_gradient,
            &system.prior_curvature,
            &system.params,
            lambda,
            1e-3,
            1.0,
            StepLimit::WholeStep,
        );
        let n = block.len();
        assert!(factor_in_place(&mut a, n));
        let mut delta = rhs;
        solve_in_place(&a, n, &mut delta);
        delta
    }

    #[test]
    fn nuisance_schur_matches_dense_solve_with_priors_and_shared_couplings() {
        let system = nuisance_system(0.0);
        let lambda = 0.9;
        let mut dense_block = BlockAcc::new(
            BlockKind::Tone,
            system.block.params.clone(),
            system.layout.total,
        );
        dense_block.full_diagonal = system.block.full_diagonal.clone();
        dense_block.hessian = system.block.hessian.clone();
        dense_block.gradient = system.gradient.clone();
        let (a, rhs) = block_system(
            &system.layout,
            &dense_block,
            &system.penalty,
            &system.prior_gradient,
            &system.prior_curvature,
            &system.params,
            lambda,
            1e-3,
            1.0,
            StepLimit::WholeStep,
        );
        let dense = dense_solution(&system, lambda);
        let mut schur = vec![0.0_f64; system.layout.total];
        assert!(solve_nuisance_schur(
            &system.layout,
            &system.block,
            &a,
            &rhs,
            &mut schur
        ));
        for (local, global) in system.block.params.iter().enumerate() {
            assert!(
                (dense[local] - schur[*global]).abs() < 1e-9,
                "index {global}: {} vs {}",
                dense[local],
                schur[*global]
            );
        }
    }

    #[test]
    fn nuisance_schur_dispatches_from_the_block_solve() {
        let system = nuisance_system(0.0);
        let dense = dense_solution(&system, 0.0);
        let mut step = vec![0.0_f64; system.layout.total];
        solve_block(
            &system.layout,
            &system.block,
            &mut step,
            &system.penalty,
            &system.prior_gradient,
            &system.prior_curvature,
            &system.params,
            &StageLambdas::default(),
            1e-3,
            1.0,
            StepLimit::WholeStep,
        );
        for (local, global) in system.block.params.iter().enumerate() {
            assert!(
                (dense[local] - step[*global]).abs() < 1e-9,
                "index {global}: {} vs {}",
                dense[local],
                step[*global]
            );
        }
    }

    /// One joint row with distinct exact and positive penalty curvature. The eliminated
    /// image, border and outer blocks are reduced against `apply_rows`, so they must carry
    /// the exact curvature; the positive stand-in would make the reduced operator something
    /// other than the Schur complement of the joint metric.
    #[test]
    fn eliminated_blocks_carry_the_row_penalty_curvature() {
        let mut exact = [[0.0_f64; DOMAIN_AXES]; DOMAIN_AXES];
        let mut positive = [[0.0_f64; DOMAIN_AXES]; DOMAIN_AXES];
        for axis in 0..DOMAIN_AXES {
            exact[axis][axis] = 1.0 + axis as f64;
            positive[axis][axis] = 3.0 * (1.0 + axis as f64);
        }
        let mut axes = [[0.0_f64; DOMAIN_AXES]; 3];
        axes[0][0] = 0.5;
        axes[1][1] = 0.4;
        axes[2][3] = 0.6;
        let derivatives = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let row = JointRow {
            columns: vec![
                (0, derivatives[0]),
                (1, derivatives[1]),
                (2, derivatives[2]),
            ],
            image: Some(0),
            residual_columns: Vec::new(),
            weight: 2.0,
            observed: crate::observation::PositiveObserved::IDENTITY,
            robust_terms: vec![0.0; 3],
            robust: 0.0,
            penalty: JointRowPenalty::from_arrays(&axes, &exact, &positive),
            second: None,
        };
        let parts = JointModelParts {
            images: vec![vec![2]],
            globals: vec![0, 1, 2],
            rows: vec![row],
            rhs: vec![0.0; 3],
            fixed: vec![1.0; 3],
            floor: vec![1.0; 3],
            penalty: Vec::new(),
            penalty_diagonal: vec![0.0; 3],
            data_diagonal: vec![0.0; 3],
            groups: Vec::new(),
            outer_count: 1,
            border_count: 1,
            image_width: 1,
            robust: false,
            second: false,
        };
        let model = parts.into_model().expect("joint model");
        let expected = |left: usize, right: usize| -> f64 {
            let mut curvature = 0.0;
            for (a, left_axis) in axes[left].iter().enumerate() {
                for (b, right_axis) in axes[right].iter().enumerate() {
                    curvature += exact[a][b] * left_axis * right_axis;
                }
            }
            2.0 * dot3(derivatives[left], derivatives[right]) + curvature
        };
        for (label, value, wanted) in [
            ("image data", model.image_data[0][0], expected(2, 2)),
            ("image outer", model.image_outer[0][0], expected(2, 0)),
            ("image border", model.image_border[0][0], expected(2, 1)),
            ("outer border", model.outer_border[0], expected(0, 1)),
            ("border data", model.border_data[0], expected(1, 1)),
        ] {
            assert!(
                (value - wanted).abs() < 1e-12,
                "{label}: {value} vs {wanted}"
            );
        }
    }

    #[test]
    fn nuisance_schur_falls_back_without_independent_image_blocks() {
        let system = nuisance_system(0.5);
        let (a, rhs) = block_system(
            &system.layout,
            &system.block,
            &system.penalty,
            &system.prior_gradient,
            &system.prior_curvature,
            &system.params,
            0.9,
            1e-3,
            1.0,
            StepLimit::WholeStep,
        );
        let mut step = vec![0.0_f64; system.layout.total];
        assert!(!solve_nuisance_schur(
            &system.layout,
            &system.block,
            &a,
            &rhs,
            &mut step
        ));
    }

    #[cfg(feature = "synth")]
    pub(super) fn joint_blocks(problem: &Problem, layers: bool) -> Vec<BlockAcc> {
        let layout = &problem.layout;
        let split = problem.images.len() > 64;
        let mut blocks: Vec<BlockAcc> = STAGES[4]
            .blocks
            .iter()
            .filter(|kind| **kind != BlockKind::Residual && !is_response_kind(**kind))
            .filter(|kind| {
                layers || !matches!(kind, BlockKind::G | BlockKind::R | BlockKind::Lambda)
            })
            .map(|kind| {
                if *kind == BlockKind::Tone && !split {
                    make_joint_tone_block(problem, ActiveColumns::ALL)
                } else {
                    make_block(problem, *kind, ActiveColumns::ALL)
                }
            })
            .collect();
        if split {
            for index in 0..problem_image_count(layout) {
                blocks.push(make_image_block(layout, index, ActiveColumns::ALL));
            }
            blocks.push(make_shared_nuisance_block(
                layout,
                ActiveColumns::ALL,
                HessianBanks::All,
            ));
        }
        blocks
    }

    /// The same joint curvature and right-hand side, assembled densely with no elimination.
    #[cfg(feature = "synth")]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dense_joint_matrix(
        layout: &Layout,
        problem: &Problem,
        params: &Params,
        options: &FitOptions,
        blocks: &[BlockAcc],
        penalties: &[Vec<f64>],
        lambdas: &StageLambdas,
        roles: &[Role],
        pass: &PassOutput,
        damping: f64,
        robust: bool,
    ) -> (Vec<f64>, Vec<f64>, Vec<usize>, Vec<usize>) {
        let mut globals: Vec<usize> = Vec::new();
        let mut local = vec![usize::MAX; layout.total];
        for block in blocks {
            for &global in &block.params {
                if local[global] == usize::MAX {
                    local[global] = globals.len();
                    globals.push(global);
                }
            }
        }
        let n = globals.len();
        let mut a = vec![0.0_f64; n * n];
        let mut rhs = vec![0.0_f64; n];
        for row in &pass.coupled_rows {
            for (position, (left, left_derivative)) in row.columns.iter().enumerate() {
                let i = local[*left as usize];
                if i == usize::MAX {
                    continue;
                }
                for (other, (right, right_derivative)) in row.columns.iter().enumerate() {
                    let j = local[*right as usize];
                    if j == usize::MAX {
                        continue;
                    }
                    a[i * n + j] += row.weight * dot3(*left_derivative, *right_derivative)
                        + penalty_pair(
                            &row.penalty_gn,
                            &row.axis_terms[position],
                            &row.axis_terms[other],
                        )
                        + if robust {
                            row.robust * row.robust_terms[position] * row.robust_terms[other]
                        } else {
                            0.0
                        };
                }
            }
        }
        for (index, block) in blocks.iter().enumerate() {
            let m = block.len();
            let lambda = block_lambda(block, lambdas);
            let (prior_gradient, prior_curvature) =
                prior_terms(problem, roles, params, options, block);
            let identity = identity_curvature(layout, block);
            let identity_slope = identity_gradient(layout, block, &params.theta);
            for (entry, &global) in block.params.iter().enumerate() {
                let i = local[global];
                let mut gradient =
                    block.gradient[entry] + prior_gradient[entry] + identity_slope[entry];
                for (other, &target) in block.params.iter().enumerate() {
                    let j = local[target];
                    let value = lambda * penalties[index][entry * m + other];
                    a[i * n + j] += value;
                    gradient += value * params.theta[target];
                }
                a[i * n + i] += identity[entry]
                    + prior_curvature[entry]
                    + damping * block.full_diagonal[entry].max(1e-12);
                rhs[i] = -gradient;
            }
        }
        (a, rhs, globals, local)
    }

    #[cfg(feature = "synth")]
    #[allow(clippy::too_many_arguments)]
    fn dense_joint_solve(
        layout: &Layout,
        problem: &Problem,
        params: &Params,
        options: &FitOptions,
        blocks: &[BlockAcc],
        penalties: &[Vec<f64>],
        lambdas: &StageLambdas,
        roles: &[Role],
        pass: &PassOutput,
        damping: f64,
        robust: bool,
    ) -> Vec<f64> {
        let (mut factor, rhs, globals, _) = dense_joint_matrix(
            layout, problem, params, options, blocks, penalties, lambdas, roles, pass, damping,
            robust,
        );
        let n = globals.len();
        assert!(
            factor_in_place(&mut factor, n),
            "dense joint curvature is not positive definite"
        );
        let mut solution = rhs;
        solve_in_place(&factor, n, &mut solution);
        let mut out = vec![0.0_f64; layout.total];
        for (index, &global) in globals.iter().enumerate() {
            out[global] = solution[index];
        }
        out
    }

    #[cfg(feature = "synth")]
    fn schur_matches_direct_joint_solve(
        images: usize,
        samples: usize,
        modes: bool,
        zero_weight: bool,
        damping: f64,
        robust: bool,
    ) {
        let mut data = crate::synth::dataset(&crate::synth::SynthConfig {
            images,
            samples_per_image: samples,
            ..crate::synth::SynthConfig::default()
        });
        if modes {
            for image in data.images.iter_mut().skip(1).step_by(2) {
                image.exposure_mode = crate::types::ExposureModeId(1);
            }
        }
        if zero_weight {
            data.images[1].trust_weight = 0.0;
        }
        let options = FitOptions {
            hessian_samples: usize::MAX,
            exposure_prior_sd: 1.0,
            exposure_mode_prior_sd: 0.5,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let params = initial_params(&problem, &options);
        let roles = prior_roles(&problem, layout);
        let lambdas = StageLambdas {
            tone: 1.0,
            tint: 1.0,
            grl: 1.0,
            ..StageLambdas::default()
        };
        let mut blocks = joint_blocks(&problem, false);
        let penalties: Vec<Vec<f64>> = blocks
            .iter()
            .map(|block| block_penalty(&problem, block))
            .collect();
        let pass = problem.pass_with_retained_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            true,
            true,
        );
        let model = JointModel::new(
            layout,
            &problem,
            &params,
            &options,
            &blocks,
            &penalties,
            &lambdas,
            &roles,
            &pass,
            1.0,
            robust,
            false,
            &ResidualMask::empty(),
        )
        .expect("joint model");
        if robust {
            let (a, _, globals, local) = dense_joint_matrix(
                layout, &problem, &params, &options, &blocks, &penalties, &lambdas, &roles, &pass,
                0.0, true,
            );
            let n = globals.len();
            for seed in 0..4usize {
                let mut v = vec![0.0_f64; model.dim];
                let mut dense = vec![0.0_f64; n];
                for index in 0..model.dim {
                    let value = ((index * 37 + seed * 101) % 23) as f64 - 11.0;
                    v[index] = value;
                    dense[local[model.globals[index]]] = value;
                }
                let mut product = vec![0.0_f64; model.dim];
                model.apply_undamped(&v, &mut product);
                for index in 0..model.dim {
                    let row = local[model.globals[index]];
                    let mut sum = 0.0;
                    for column in 0..n {
                        sum += a[row * n + column] * dense[column];
                    }
                    assert!(
                        (product[index] - sum).abs() <= 1e-8 * sum.abs().max(1.0),
                        "robust operator entry {index}: model {} dense {}",
                        product[index],
                        sum
                    );
                }
            }
            return;
        }
        let solve = JointSolve::new(&model, damping).expect("factorization");
        let solution = solve
            .solve(&model, 1e-12, None, None)
            .expect("resolved joint solve");
        let dense = dense_joint_solve(
            layout, &problem, &params, &options, &blocks, &penalties, &lambdas, &roles, &pass,
            damping, robust,
        );
        let mut product = vec![0.0_f64; model.dim];
        model.apply_undamped(&solution.delta, &mut product);
        for (index, value) in product.iter_mut().enumerate() {
            *value += damping * model.data_diagonal[index].max(1e-12) * solution.delta[index];
        }
        let mut blocks = vec![0.0_f64; 3];
        for index in 0..model.dim {
            let residual = product[index] - model.rhs[index];
            let slot = if index < model.outer_count {
                0
            } else if index < model.outer_count + model.border_count {
                1
            } else {
                2
            };
            blocks[slot] = blocks[slot].max(residual.abs());
        }
        assert!(
            solution.relative_residual < 1e-9,
            "recovered joint residual {} iterations {} failure {:?} q {} dim {} block residuals {blocks:?}",
            solution.relative_residual,
            solution.iterations,
            solution.failure,
            model.outer_count,
            model.dim
        );
        let mut largest = 0.0_f64;
        for (index, &global) in model.globals.iter().enumerate() {
            largest = largest.max((solution.delta[index] - dense[global]).abs());
        }
        assert!(
            largest < 1e-8,
            "Schur and direct joint steps differ by {largest}"
        );
    }

    #[cfg(feature = "synth")]
    #[test]
    fn schur_matches_direct_joint_solve_with_modes_and_weak_exposure_priors() {
        schur_matches_direct_joint_solve(4, 32, true, false, 1e-2, false);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn schur_matches_direct_joint_solve_with_a_zero_weight_image() {
        schur_matches_direct_joint_solve(3, 32, true, true, 1e-3, false);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn schur_matches_direct_joint_solve_below_the_nuisance_split() {
        schur_matches_direct_joint_solve(64, 4, true, false, 1e-2, false);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn schur_matches_direct_joint_solve_above_the_nuisance_split() {
        schur_matches_direct_joint_solve(65, 4, true, false, 1e-2, false);
    }

    #[cfg(feature = "synth")]
    #[test]
    fn schur_matches_direct_joint_solve_with_the_robust_correction() {
        schur_matches_direct_joint_solve(4, 32, true, false, 1e-2, true);
    }

    #[cfg(feature = "synth")]
    fn one_coordinate_certificate(identity_scale: f64, rhs: f64) -> StationarityReport {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 1,
            samples_per_image: 8,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            identity_scale,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let mut params = initial_params(&problem, &options);
        params.theta[layout.tone_c0] = layout.identity_mean(layout.tone_c0);
        let roles = prior_roles(&problem, layout);
        let mut block = BlockAcc::new(BlockKind::Tone, vec![layout.tone_c0], layout.total);
        block.hessian[0] = 4.0;
        block.full_diagonal[0] = 4.0;
        block.gradient[0] = -rhs;
        let mut pass = problem.pass(
            &params,
            ActiveColumns::ALL,
            &mut [],
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        pass.coupled_rows = vec![crate::problem::HessianRow {
            columns: vec![(layout.tone_c0 as u32, [2.0, 0.0, 0.0])],
            weight: 1.0,
            observed: crate::observation::PositiveObserved::IDENTITY,
            robust_terms: vec![0.0],
            robust: 0.0,
            axis_terms: vec![[0.0; DOMAIN_AXES]; 1],
            penalty: [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            penalty_gn: [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            curvature: None,
            residual_columns: Vec::new(),
            layers: vec![None; 1],
            layer_weights: vec![[0.0; 4]; 1],
            layer_slopes: vec![0.0; 1],
            motion: [0.0; 3],
            tint: [0.0; 4],
            second: Box::new([0.0; 81]),
        }];
        stationarity_bound(
            layout,
            &problem,
            &params,
            &options,
            &[block],
            &[vec![0.0]],
            &options.initial_lambdas,
            &roles,
            &pass,
            1.0,
            &mut None,
            &ResidualMask::empty(),
            CertificateOrigin::FinalStage,
        )
    }

    #[cfg(feature = "synth")]
    #[test]
    fn certificate_reports_the_exact_decrement_of_a_resolved_system() {
        let report = one_coordinate_certificate(1.0, 2.0);
        match report.certificate {
            StationarityCertificate::CertifiedNonstationary { lower } => {
                // `g²/(2H)` with data curvature 4 plus the tone prior's 1/8².
                let expected = 2.0 * 2.0 / (2.0 * (4.0 + 1.0 / 64.0));
                assert!(
                    (lower.get() - expected).abs() < 1e-9,
                    "lower {}",
                    lower.get()
                );
            }
            other => panic!("expected a nonstationary lower bound, got {other:?}"),
        }
    }

    #[cfg(feature = "synth")]
    #[test]
    fn certificate_rejects_a_missing_prior_floor() {
        let report = one_coordinate_certificate(0.0, 2.0);
        assert!(
            !report.certificate.is_certified_stationary(),
            "zero prior floor certified stationarity: {:?}",
            report.certificate
        );
    }

    #[cfg(feature = "synth")]
    #[test]
    fn zero_reduced_rhs_certifies_an_exact_stationary_state() {
        let report = one_coordinate_certificate(1.0, 0.0);
        match report.certificate {
            StationarityCertificate::CertifiedStationary { upper } => {
                assert_eq!(upper.get(), 0.0);
            }
            other => panic!("expected a stationary upper bound, got {other:?}"),
        }
    }

    #[cfg(feature = "synth")]
    #[test]
    fn zero_reduced_rhs_recovers_nonzero_image_motion() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            images: 1,
            samples_per_image: 8,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            exposure_prior_sd: 1.0,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = &problem.layout;
        let params = initial_params(&problem, &options);
        let roles = prior_roles(&problem, layout);
        let blocks = [
            BlockAcc::new(BlockKind::Tone, vec![layout.tone_c0], layout.total),
            BlockAcc::new(
                BlockKind::Nuisance,
                vec![layout.image(0).start],
                layout.total,
            ),
        ];
        let pass = problem.pass(
            &params,
            ActiveColumns::ALL,
            &mut [],
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        let mut model = JointModel::new(
            layout,
            &problem,
            &params,
            &options,
            &blocks,
            &[vec![0.0], vec![0.0]],
            &options.initial_lambdas,
            &roles,
            &pass,
            1.0,
            false,
            false,
            &ResidualMask::empty(),
        )
        .expect("joint model");
        model.rhs.fill(0.0);
        model.rhs[model.image_range[0].0] = 2.0;
        let solve = JointSolve::new(&model, 0.0).expect("factor");
        let solution = solve
            .solve(&model, CERTIFICATE_TOLERANCE, None, None)
            .expect("recover image motion");
        assert_eq!(solution.delta, [0.0, 2.0]);
        assert_eq!(solution.relative_residual, 0.0);
    }
}

#[cfg(all(test, feature = "synth"))]
mod accounting_tests;
#[cfg(all(test, feature = "synth"))]
mod censoring_tests;
#[cfg(all(test, feature = "synth"))]
mod coupled_tests;
#[cfg(all(test, feature = "synth"))]
mod tone_prior_tests;

/// Exact-Hessian harness for the joint step model (test only).
#[cfg(all(test, feature = "synth"))]
mod curvature_tests {
    use super::*;

    struct Fixture {
        problem: Problem,
        truth: looklab_model::Look,
    }

    impl Fixture {
        fn new(images: usize, samples: usize, seed: u64) -> Self {
            let data = crate::synth::dataset(&crate::synth::SynthConfig {
                seed,
                images,
                samples_per_image: samples,
                ..crate::synth::SynthConfig::default()
            });
            let options = FitOptions::default();
            let problem = Problem::new_with(&data.images, None, &options).expect("problem");
            Self {
                problem,
                truth: data.truth,
            }
        }

        fn params(&self) -> Params {
            let mut params = params_from_look(&self.problem, &self.truth);
            let layout = &self.problem.layout;
            for (offset, index) in layout.g.clone().enumerate() {
                params.theta[index] += 0.02 * (1 + offset % 3) as f64;
            }
            for (offset, index) in layout.r.clone().enumerate() {
                params.theta[index] -= 0.01 * (1 + offset % 2) as f64;
            }
            for (offset, index) in layout.lambda.clone().enumerate() {
                params.theta[index] += 0.005 * (1 + offset % 4) as f64;
            }
            for (offset, index) in layout.tint_a.clone().enumerate() {
                params.theta[index] += 0.01 * (1 + offset % 2) as f64;
            }
            for (offset, index) in layout.tone_beta.clone().enumerate() {
                params.theta[index] += 0.02 * (1 + offset % 3) as f64;
            }
            params
        }
    }

    struct Noise {
        state: u64,
    }

    impl Noise {
        fn signed(&mut self) -> f64 {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            2.0 * ((self.state >> 11) as f64 / (1u64 << 53) as f64) - 1.0
        }
    }

    fn dot(a: &[f64], b: &[f64]) -> f64 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn single_sample_data_terms_match_differences() {
        let fixture = Fixture::new(1, 8, 0x5eed_1234);
        let problem = &fixture.problem;
        let params = fixture.params();
        let nu = problem.nu;
        let layout = &problem.layout;

        // The likelihood's data part for one sample, its Jacobian and residual.
        let sample_terms = |params: &Params, index: usize| {
            let look = params.look();
            let sample = &problem.samples[index];
            let image = sample.image as usize;
            let context = problem.image_ctx(params, image);
            let columns = problem.column_map(params, image, ActiveColumns::ALL);
            let mut jac = crate::predict::Jac::default();
            let out = crate::predict::evaluate_sample(
                &look,
                layout,
                &context,
                &columns,
                sample.rgb,
                params.clip_k(),
                &[],
                &sample.target,
                &mut jac,
            );
            let sigma = params.sigma(problem.images[image].contributor);
            let squared = dot(&out.residual, &out.residual);
            let loss = sample.weight
                * (0.5 * (nu + 3.0) * libm::log1p(squared / (nu * sigma * sigma))
                    + 1.5 * libm::log(sigma * sigma));
            let alpha = sample.weight * (nu + 3.0) / (nu * sigma * sigma + squared);
            (loss, out.residual, jac.cols, jac.derivs, alpha)
        };

        let mut noise = Noise {
            state: 0x0bad_c0de_1234_5678,
        };
        for index in [0usize, 3] {
            let (loss, residual, cols, derivs, alpha) = sample_terms(&params, index);
            assert!(loss.is_finite());
            let mut v = vec![0.0_f64; layout.total];
            for (column, _) in cols.iter().zip(&derivs) {
                let column = *column as usize;
                let scale = match kind_of(layout, column) {
                    Some(BlockKind::Tone) => 0.05,
                    Some(BlockKind::Tint) => 0.02,
                    Some(BlockKind::G | BlockKind::R | BlockKind::Lambda) => 0.01,
                    _ => 0.0,
                };
                v[column] = scale * noise.signed();
            }
            let projected = |derivs: &[[f64; 3]], cols: &[u32]| {
                let mut out = [0.0_f64; 3];
                for (column, derivative) in cols.iter().zip(derivs) {
                    let value = v[*column as usize];
                    out[0] += derivative[0] * value;
                    out[1] += derivative[1] * value;
                    out[2] += derivative[2] * value;
                }
                out
            };
            let gradient_along = |params: &Params| -> (f64, f64) {
                let (_, residual, cols, derivs, alpha) = sample_terms(params, index);
                let mut projected = [0.0_f64; 3];
                for (column, derivative) in cols.iter().zip(&derivs) {
                    let value = v[*column as usize];
                    projected[0] += derivative[0] * value;
                    projected[1] += derivative[1] * value;
                    projected[2] += derivative[2] * value;
                }
                (alpha * dot(&residual, &projected), alpha)
            };
            let h = 1e-6;
            let mut plus = params.clone();
            let mut minus = params.clone();
            for (slot, value) in v.iter().enumerate() {
                plus.theta[slot] += h * value;
                minus.theta[slot] -= h * value;
            }
            let (gradient, _) = gradient_along(&params);
            let (gradient_plus, _) = gradient_along(&plus);
            let (gradient_minus, _) = gradient_along(&minus);
            let finite = (gradient_plus - gradient_minus) / (2.0 * h);
            let (loss_plus, _, _, _, _) = sample_terms(&plus, index);
            let (loss_minus, _, _, _, _) = sample_terms(&minus, index);
            let first = (loss_plus - loss_minus) / (2.0 * h);
            // Model pieces at the base point.
            let base_projection = projected(&derivs, &cols);
            let gn = alpha * dot(&base_projection, &base_projection);
            let mut robust_terms = Vec::with_capacity(cols.len());
            for derivative in &derivs {
                robust_terms.push(dot(&derivative[..], &residual));
            }
            let mut robust_projection = 0.0;
            for (column, term) in cols.iter().zip(&robust_terms) {
                robust_projection += term * v[*column as usize];
            }
            let squared = dot(&residual, &residual);
            let sigma =
                params.sigma(problem.images[problem.samples[index].image as usize].contributor);
            let q = nu * sigma * sigma + squared;
            let robust = -2.0 * (nu + 3.0) / (q * q)
                * sample_weight(problem, index)
                * robust_projection
                * robust_projection;
            let (_, _, cols_plus, derivs_plus, _) = sample_terms(&plus, index);
            let (_, _, cols_minus, derivs_minus, _) = sample_terms(&minus, index);
            assert_eq!(cols, cols_plus);
            assert_eq!(cols, cols_minus);
            let mut accel = 0.0;
            for channel in 0..3 {
                let plus_projection = projected(&derivs_plus, &cols_plus)[channel];
                let minus_projection = projected(&derivs_minus, &cols_minus)[channel];
                accel += residual[channel] * (plus_projection - minus_projection) / (2.0 * h);
            }
            let accel = alpha * accel;
            println!(
                "sample {index}: gradient {gradient:.9e} difference {first:.9e} | loss {loss:.9e}"
            );
            println!(
                "  curvature: finite {finite:.9e} gn {gn:.9e} robust {robust:.9e} accel {accel:.9e} sum {:.9e}",
                gn + robust + accel
            );
            let scale = finite.abs().max(1.0);
            assert!(
                (gradient - first).abs() <= 1e-5 * scale,
                "gradient {gradient:.9e} vs difference {first:.9e}"
            );
            assert!(
                (gn + robust + accel - finite).abs() <= 1e-4 * scale,
                "model curvature {:.9e} vs finite {finite:.9e}",
                gn + robust + accel
            );
        }
    }

    fn sample_weight(problem: &Problem, index: usize) -> f64 {
        problem.samples[index].weight
    }

    #[test]
    fn single_sample_columns_match_differences() {
        let fixture = Fixture::new(2, 24, 0x5eed_1234);
        let problem = &fixture.problem;
        let params = fixture.params();
        let layout = &problem.layout;
        let nu = problem.nu;

        let sample_terms = |params: &Params, index: usize| {
            let look = params.look();
            let sample = &problem.samples[index];
            let image = sample.image as usize;
            let context = problem.image_ctx(params, image);
            let columns = problem.column_map(params, image, ActiveColumns::ALL);
            let mut jac = crate::predict::Jac::default();
            let out = crate::predict::evaluate_sample(
                &look,
                layout,
                &context,
                &columns,
                sample.rgb,
                params.clip_k(),
                &[],
                &sample.target,
                &mut jac,
            );
            let sigma = params.sigma(problem.images[image].contributor);
            let squared = dot(&out.residual, &out.residual);
            let alpha = sample.weight * (nu + 3.0) / (nu * sigma * sigma + squared);
            let terms: Vec<f64> = jac
                .derivs
                .iter()
                .map(|derivative| dot(&derivative[..], &out.residual))
                .collect();
            (out.residual, jac.cols, jac.derivs, alpha, squared, terms)
        };

        let mut noise = Noise {
            state: 0x0bad_c0de_1234_5678,
        };
        let mut v = vec![0.0_f64; layout.total];
        for global in layout.tone_c0..layout.lambda.end {
            let scale = match kind_of(layout, global) {
                Some(BlockKind::Tone) => 0.05,
                Some(BlockKind::Tint) => 0.02,
                Some(BlockKind::G | BlockKind::R | BlockKind::Lambda) => 0.01,
                _ => 0.0,
            };
            v[global] = scale * noise.signed();
        }
        let h = 1e-6;
        let mut plus = params.clone();
        let mut minus = params.clone();
        for (slot, value) in v.iter().enumerate() {
            plus.theta[slot] += h * value;
            minus.theta[slot] -= h * value;
        }
        let mut total = 0.0_f64;
        let mut modelled_total = 0.0_f64;
        let mut worst = (0.0_f64, 0usize);
        for index in 0..problem.samples.len() {
            let (residual, cols, derivs, alpha, squared, terms) = sample_terms(&params, index);
            let (_, cols_plus, derivs_plus, alpha_plus, _, terms_plus) = sample_terms(&plus, index);
            let (_, cols_minus, derivs_minus, alpha_minus, _, terms_minus) =
                sample_terms(&minus, index);
            assert_eq!(cols, cols_plus);
            assert_eq!(cols, cols_minus);
            let mut projected = [0.0_f64; 3];
            let mut robust_projection = 0.0;
            for (column, derivative) in cols.iter().zip(&derivs) {
                let value = v[*column as usize];
                for channel in 0..3 {
                    projected[channel] += derivative[channel] * value;
                }
            }
            for (column, term) in cols.iter().zip(&terms) {
                robust_projection += term * v[*column as usize];
            }
            let image = problem.samples[index].image as usize;
            let sigma = params.sigma(problem.images[image].contributor);
            let q = nu * sigma * sigma + squared;
            let robust = -2.0 * (nu + 3.0) / (q * q) * problem.samples[index].weight;
            let mut exact_norm = 0.0_f64;
            let mut model_norm = 0.0_f64;
            let mut gap_norm = 0.0_f64;
            for position in 0..cols.len() {
                let exact = (alpha_plus * terms_plus[position]
                    - alpha_minus * terms_minus[position])
                    / (2.0 * h);
                let mut accel = 0.0;
                for channel in 0..3 {
                    accel += alpha
                        * residual[channel]
                        * (derivs_plus[position][channel] - derivs_minus[position][channel])
                        / (2.0 * h);
                }
                let gn = alpha
                    * (derivs[position][0] * projected[0]
                        + derivs[position][1] * projected[1]
                        + derivs[position][2] * projected[2]);
                let modelled = gn + robust * terms[position] * robust_projection + accel;
                exact_norm += exact * exact;
                model_norm += modelled * modelled;
                gap_norm += (exact - modelled) * (exact - modelled);
            }
            total += exact_norm;
            modelled_total += model_norm;
            let relative = gap_norm.sqrt() / exact_norm.sqrt().max(1e-12);
            if relative > worst.0 {
                worst = (relative, index);
            }
        }
        println!(
            "columns: |exact| {:.6e} |model| {:.6e} worst relative gap {:.3e} at sample {}",
            total.sqrt(),
            modelled_total.sqrt(),
            worst.0,
            worst.1
        );
        assert!(worst.0 < 1e-5, "relative gap {:.3e}", worst.0);
    }
}

/// Held-image exposure/WB conditioning with a known Look (test only).
#[cfg(all(test, feature = "synth"))]
mod held_nuisance_tests {
    use super::*;

    struct Held {
        problem: Problem,
        options: FitOptions,
        active: ActiveColumns,
        blocks: Vec<BlockAcc>,
        penalties: Vec<Vec<f64>>,
        roles: Vec<Role>,
        params: Params,
        lambdas: StageLambdas,
    }

    impl Held {
        fn new(
            images: &[FitImage],
            look: &looklab_model::Look,
            options: &FitOptions,
            clip_k: f64,
        ) -> Self {
            let problem = Problem::new_with(images, None, options).expect("problem");
            let layout = problem.layout.clone();
            let mut params = params_from_look(&problem, look);
            for index in 0..problem.images.len() {
                let range = layout.image(index);
                params.theta[range.start] = problem.images[index].exposure_hint.clamp(-8.0, 8.0);
                params.theta[range.start + 1] = 0.0;
                params.theta[range.start + 2] = 0.0;
            }
            params.theta[layout.clip] = crate::layout::clip_coordinate(clip_k);
            let active = ActiveColumns {
                image: true,
                mode: false,
                wb: true,
                clip: false,
                response: false,
            };
            let blocks: Vec<BlockAcc> = (0..problem.images.len())
                .map(|index| make_image_block(&layout, index, active))
                .collect();
            let penalties: Vec<Vec<f64>> = blocks
                .iter()
                .map(|block| block_penalty(&problem, block))
                .collect();
            let roles = prior_roles(&problem, &layout);
            Self {
                problem,
                options: *options,
                active,
                blocks,
                penalties,
                roles,
                params,
                lambdas: options.initial_lambdas,
            }
        }

        /// Objective and pass at `params`, with the image blocks rebuilt.
        fn objective_at(&mut self, params: &Params) -> (f64, usize, usize, bool) {
            for block in &mut self.blocks {
                block.reset();
            }
            let pass = self.problem.pass(
                params,
                self.active,
                &mut self.blocks,
                false,
                false,
                false,
                IntentFilter::All,
            );
            let cost = pass.cost
                + total_cost(
                    &self.problem,
                    params,
                    &self.blocks,
                    &self.penalties,
                    &self.lambdas,
                    &self.options,
                );
            (
                cost,
                pass.active_samples,
                pass.hessian_rows,
                pass.infeasible,
            )
        }

        fn objective(&mut self) -> (f64, usize, usize, bool) {
            let params = self.params.clone();
            self.objective_at(&params)
        }

        /// One diagnostic row per image block.
        fn probe(&mut self, label: &str) {
            let (cost, active, rows, infeasible) = self.objective();
            let scale = active.max(1) as f64 / rows.max(1) as f64;
            eprintln!(
                "{label}: cost {cost:.12e} samples {active} hessian-rows {rows} infeasible {infeasible} scale {scale:.6e}"
            );
            for index in 0..self.blocks.len() {
                let n = self.blocks[index].len();
                let (
                    gradient,
                    corrected,
                    gn,
                    off,
                    factors,
                    solved,
                    predicted,
                    block_step,
                    globals,
                    model_matrix,
                ) = {
                    let block = &self.blocks[index];
                    let n = block.len();
                    let lambda = block_lambda(block, &self.lambdas);
                    let gradient = block_gradients(
                        &self.problem.layout,
                        &self.problem,
                        &self.params,
                        &self.options,
                        block,
                        &self.penalties[index],
                        lambda,
                        &self.roles,
                    );
                    let (prior_gradient, prior_curvature) = prior_terms(
                        &self.problem,
                        &self.roles,
                        &self.params,
                        &self.options,
                        block,
                    );
                    let corrected: Vec<f64> =
                        (0..n).map(|i| block.hessian[i * n + i] * scale).collect();
                    let gn = block.full_diagonal.clone();
                    let mut factors = Vec::new();
                    for damping in [1e-3, 1e0, 1e3, 1e6] {
                        let (a, _) = block_system(
                            &self.problem.layout,
                            block,
                            &self.penalties[index],
                            &prior_gradient,
                            &prior_curvature,
                            &self.params,
                            lambda,
                            damping,
                            scale,
                            StepLimit::WholeStep,
                        );
                        let mut factor = a.clone();
                        if factor_in_place(&mut factor, n) {
                            factors.push(damping);
                        }
                    }
                    let mut step = vec![0.0_f64; self.problem.layout.total];
                    let outcome = solve_block(
                        &self.problem.layout,
                        block,
                        &mut step,
                        &self.penalties[index],
                        &prior_gradient,
                        &prior_curvature,
                        &self.params,
                        &self.lambdas,
                        1e-3,
                        scale,
                        StepLimit::WholeStep,
                    );
                    let predicted = match outcome {
                        BlockStep::Solved(value) => value,
                        BlockStep::Failed => f64::NAN,
                    };
                    let globals = block.params.clone();
                    let block_step: Vec<f64> = globals.iter().map(|global| step[*global]).collect();
                    let off: Vec<f64> = (0..n)
                        .flat_map(|i| ((i + 1)..n).map(move |j| block.hessian[i * n + j] * scale))
                        .collect();
                    let (model_matrix, _) = block_system(
                        &self.problem.layout,
                        block,
                        &self.penalties[index],
                        &prior_gradient,
                        &prior_curvature,
                        &self.params,
                        lambda,
                        0.0,
                        scale,
                        StepLimit::WholeStep,
                    );
                    (
                        gradient,
                        corrected,
                        gn,
                        off,
                        factors,
                        matches!(outcome, BlockStep::Solved(_)),
                        predicted,
                        block_step,
                        globals,
                        model_matrix,
                    )
                };
                let largest = gradient
                    .iter()
                    .fold(0.0_f64, |largest, value| largest.max(value.abs()));
                let t = if largest > 0.0 { 1e-3 / largest } else { 0.0 };
                let mut descent = self.params.clone();
                for (local, global) in globals.iter().enumerate() {
                    descent.theta[*global] -= t * gradient[local];
                }
                let descent_cost = self.objective_at(&descent).0;
                let mut trial = self.params.clone();
                for (local, global) in globals.iter().enumerate() {
                    trial.theta[*global] += block_step[local];
                }
                let trial_cost = self.objective_at(&trial).0;
                let largest_step = block_step
                    .iter()
                    .fold(0.0_f64, |largest, value| largest.max(value.abs()));
                let h = 1e-3;
                let (model_curvature, true_curvature) = if largest_step > 0.0 {
                    let direction: Vec<f64> = block_step
                        .iter()
                        .map(|value| value / largest_step)
                        .collect();
                    let mut plus = self.params.clone();
                    let mut minus = self.params.clone();
                    for (local, global) in globals.iter().enumerate() {
                        plus.theta[*global] += h * direction[local];
                        minus.theta[*global] -= h * direction[local];
                    }
                    let plus_cost = self.objective_at(&plus).0;
                    let minus_cost = self.objective_at(&minus).0;
                    let mut curvature = 0.0_f64;
                    for i in 0..n {
                        let mut row = 0.0_f64;
                        for j in 0..n {
                            row += model_matrix[i * n + j] * direction[j];
                        }
                        curvature += direction[i] * row;
                    }
                    (curvature, (plus_cost - 2.0 * cost + minus_cost) / (h * h))
                } else {
                    (f64::NAN, f64::NAN)
                };
                eprintln!(
                    "{label} block {index} model-curvature {model_curvature:.6e} true-curvature {true_curvature:.6e} ratio {:.6e}",
                    model_curvature / true_curvature
                );
                eprintln!(
                    "{label} block {index} gradient {gradient:?} corrected-diagonal {corrected:?} gn-diagonal {gn:?} off-diagonal {off:?}"
                );
                eprintln!(
                    "{label} block {index} factor-at {factors:?} solved {solved} predicted {predicted:.6e} step {block_step:?}"
                );
                eprintln!(
                    "{label} block {index} cost {cost:.12e} step-cost {trial_cost:.12e} descent-cost {descent_cost:.12e} t {t:.3e}"
                );
            }
        }
    }

    fn fixture(seed: u64, exposure_sd: f64, wb_sd: f64) -> crate::synth::SyntheticDataset {
        crate::synth::dataset(&crate::synth::SynthConfig {
            seed,
            images: 4,
            samples_per_image: 200,
            exposure_sd,
            wb_sd,
            ..crate::synth::SynthConfig::default()
        })
    }

    fn options() -> FitOptions {
        FitOptions {
            max_samples_per_image: 200,
            hessian_samples: 500,
            max_sweeps: 64,
            sweep_budget: 2_000_000.0,
            ..FitOptions::default()
        }
    }

    #[test]
    fn held_nuisance_conditioning_converges_with_a_known_look() {
        let data = fixture(0x5eed_1234, 0.25, 0.015);
        let options = options();
        let held = &data.images[..2];
        let mut state = Held::new(held, &data.truth, &options, data.clip_k);
        state.probe("known-look");
        let conditioned =
            condition_nuisances(held, &options, &data.truth, None, data.clip_k).expect("condition");
        eprintln!(
            "known-look conditioned converged {} accepted {} attempts {} damping {:.3e} step {:.3e} gradient {:.3e}",
            conditioned.converged,
            conditioned.accepted,
            conditioned.attempts,
            conditioned.damping,
            conditioned.last_step,
            conditioned.gradient_max
        );
        assert!(
            conditioned.converged,
            "conditioning did not converge: accepted {} attempts {} damping {:.3e} gradient {:.3e}",
            conditioned.accepted,
            conditioned.attempts,
            conditioned.damping,
            conditioned.gradient_max
        );
        assert!(
            conditioned.accepted > 0,
            "the injected offsets must need a step: gradient {:.3e}",
            conditioned.gradient_max
        );
        assert!(
            conditioned.gradient_max <= STATIONARY_GRADIENT,
            "converged at gradient {:.3e}",
            conditioned.gradient_max
        );
        let mut tail = Held::new(held, &data.truth, &options, data.clip_k);
        for (index, nuisance) in conditioned.images.iter().enumerate() {
            let range = tail.problem.layout.image(index);
            tail.params.theta[range.start] = nuisance.exposure;
            tail.params.theta[range.start + 1] = nuisance.wb_log_r;
            tail.params.theta[range.start + 2] = nuisance.wb_log_b;
        }
        tail.probe("conditioned");
        for (index, nuisance) in conditioned.images.iter().enumerate() {
            let truth = data.nuisances[index];
            eprintln!(
                "known-look image {index} exposure {:.6e} (truth {:.6e}) wb-r {:.6e} (truth {:.6e}) wb-b {:.6e} (truth {:.6e})",
                nuisance.exposure,
                truth.exposure,
                nuisance.wb_log_r,
                truth.wb_log_r,
                nuisance.wb_log_b,
                truth.wb_log_b
            );
            assert!(
                (nuisance.exposure - truth.exposure).abs() < 0.1,
                "image {index} exposure {} against {}",
                nuisance.exposure,
                truth.exposure
            );
            assert!(
                (nuisance.wb_log_r - truth.wb_log_r).abs() < 0.02
                    && (nuisance.wb_log_b - truth.wb_log_b).abs() < 0.02,
                "image {index} WB {} {} against {} {}",
                nuisance.wb_log_r,
                nuisance.wb_log_b,
                truth.wb_log_r,
                truth.wb_log_b
            );
        }
    }

    #[test]
    fn held_nuisance_conditioning_recovers_a_zero_injection_fixture() {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed: 0x5eed_1234,
            images: 2,
            samples_per_image: 200,
            noise_ucs: 0.0,
            exposure_sd: 0.0,
            wb_sd: 0.0,
            hint_sd: 0.0,
            ..crate::synth::SynthConfig::default()
        });
        let options = options();
        let mut state = Held::new(&data.images, &data.truth, &options, data.clip_k);
        state.probe("zero-injection");
        let conditioned =
            condition_nuisances(&data.images, &options, &data.truth, None, data.clip_k)
                .expect("condition");
        eprintln!(
            "zero-injection conditioned converged {} accepted {} attempts {} damping {:.3e} step {:.3e} gradient {:.3e}",
            conditioned.converged,
            conditioned.accepted,
            conditioned.attempts,
            conditioned.damping,
            conditioned.last_step,
            conditioned.gradient_max
        );
        assert!(
            conditioned.converged,
            "zero-injection conditioning did not converge: accepted {} attempts {} damping {:.3e} gradient {:.3e}",
            conditioned.accepted,
            conditioned.attempts,
            conditioned.damping,
            conditioned.gradient_max
        );
        assert!(
            conditioned.gradient_max <= STATIONARY_GRADIENT,
            "converged at gradient {:.3e}",
            conditioned.gradient_max
        );
        for nuisance in &conditioned.images {
            assert!(
                nuisance.exposure.abs() <= options.exposure_prior_sd,
                "exposure {} outside one prior sigma",
                nuisance.exposure
            );
            assert!(
                nuisance.wb_log_r.abs() <= options.capture_wb_prior_sd.0
                    && nuisance.wb_log_b.abs() <= options.capture_wb_prior_sd.0,
                "WB {} {} outside one prior sigma",
                nuisance.wb_log_r,
                nuisance.wb_log_b
            );
        }
    }
}

/// One-shot diagnostic of the stalled fold-1 joint step (test only).
#[cfg(all(test, feature = "synth"))]
mod fold_probe {
    use super::*;

    struct State {
        problem: Problem,
        layout: Layout,
        options: FitOptions,
        blocks: Vec<BlockAcc>,
        penalties: Vec<Vec<f64>>,
        roles: Vec<Role>,
        params: Params,
        lambdas: StageLambdas,
        pass: PassOutput,
        data_scale: f64,
        cost: f64,
    }

    impl State {
        /// Objective and feasibility at `params`, with the final-stage pass.
        fn objective(&self, params: &Params) -> (f64, bool) {
            let trial = self.problem.pass(
                params,
                STAGES[4].active,
                &mut [],
                false,
                false,
                STAGES[4].neutral,
                IntentFilter::NativeOnly,
            );
            let cost = trial.cost
                + total_cost(
                    &self.problem,
                    params,
                    &self.blocks,
                    &self.penalties,
                    &self.lambdas,
                    &self.options,
                );
            (cost, trial.infeasible)
        }

        /// Objective split into pass cost, prior, penalty plus identity, and the residual block.
        fn components(&self, params: &Params) -> [f64; 4] {
            let trial = self.problem.pass(
                params,
                STAGES[4].active,
                &mut [],
                false,
                false,
                STAGES[4].neutral,
                IntentFilter::NativeOnly,
            );
            let mut penalty = 0.0_f64;
            let mut identity = 0.0_f64;
            let mut residual = 0.0_f64;
            for (index, block) in self.blocks.iter().enumerate() {
                if block.kind == BlockKind::Residual {
                    residual += residual_cost(
                        &self.layout,
                        &params.theta,
                        lam(&self.lambdas, BlockKind::Residual),
                    );
                    continue;
                }
                penalty += block_lambda(block, &self.lambdas)
                    * penalty_value(&params.theta, &block.params, &self.penalties[index]);
                identity += identity_cost(&self.layout, block, &params.theta);
            }
            [
                trial.cost,
                prior_cost(&self.problem, params, &self.options),
                penalty + identity,
                residual,
            ]
        }
    }

    fn fold_one_state() -> State {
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
        let kept: Vec<FitImage> = data.images[..2].to_vec();
        let result = run_quick(&kept, &options, None, None).expect("quick fit");
        eprintln!(
            "fold1 fit converged {} sweeps {} evaluations {} cost {:.12e} excluded {}",
            result.diagnostics.converged,
            result.diagnostics.sweeps,
            result.diagnostics.evaluations,
            result.diagnostics.final_cost,
            result.diagnostics.excluded_samples
        );
        let problem = Problem::new_with(&kept, None, &options).expect("problem");
        let layout = problem.layout.clone();
        let mut params = params_from_look(&problem, &result.look);
        for (index, nuisance) in result.images.iter().enumerate() {
            let range = layout.image(index);
            params.theta[range.start] = nuisance.exposure;
            params.theta[range.start + 1] = nuisance.wb_log_r;
            params.theta[range.start + 2] = nuisance.wb_log_b;
        }
        for (contributor, sigma) in &result.diagnostics.sigma_v {
            if let Some(index) = problem
                .contributors
                .iter()
                .position(|value| value == contributor)
            {
                params.theta[layout.sigma_of(index)] = libm::log(*sigma);
            }
        }
        params.theta[layout.clip] = crate::layout::clip_coordinate(result.realization.clip_k);
        let lambdas = result.lambdas;
        let roles = prior_roles(&problem, &layout);
        let kinds: Vec<BlockKind> = STAGES[4]
            .blocks
            .iter()
            .copied()
            .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
            .filter(|kind| !is_response_kind(*kind))
            .collect();
        let mut blocks: Vec<BlockAcc> = kinds
            .iter()
            .map(|kind| {
                if *kind == BlockKind::Tone {
                    make_joint_tone_block(&problem, STAGES[4].active)
                } else {
                    make_block(&problem, *kind, STAGES[4].active)
                }
            })
            .collect();
        let penalties: Vec<Vec<f64>> = blocks
            .iter()
            .map(|block| block_penalty(&problem, block))
            .collect();
        let pass = problem.pass_with_retained_rows(
            &params,
            STAGES[4].active,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
            true,
            problem.samples.len() <= FULL_ROW_LIMIT,
        );
        let data_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        let cost =
            pass.cost + total_cost(&problem, &params, &blocks, &penalties, &lambdas, &options);
        State {
            problem,
            layout,
            options,
            blocks,
            penalties,
            roles,
            params,
            lambdas,
            pass,
            data_scale,
            cost,
        }
    }

    fn shifted(state: &State, model: &JointModel<'_>, delta: &[f64], h: f64) -> Params {
        let mut trial = state.params.clone();
        for (index, value) in delta.iter().enumerate() {
            trial.theta[model.globals[index]] += h * value;
        }
        trial
    }

    /// Joint step on the joint globals, the independent residual step, then the pin.
    fn trial_params(
        state: &State,
        model: &JointModel<'_>,
        delta: &[f64],
        residual_delta: &[f64],
    ) -> Params {
        let mut step = vec![0.0_f64; state.layout.total];
        for (index, value) in delta.iter().enumerate() {
            step[model.globals[index]] = *value;
        }
        let mut trial = state.params.clone();
        apply_step_unclamped(&mut trial, &step);
        for (index, value) in residual_delta.iter().enumerate() {
            trial.theta[state.layout.residual.start + index] += value;
        }
        if !residual_delta.is_empty() {
            ResidualMask::from_samples(&state.pass.residual_samples)
                .pin(&mut trial.theta[state.layout.residual.clone()]);
        }
        trial
    }

    fn residual_shifted(state: &State, residual_delta: &[f64], h: f64) -> Params {
        let mut trial = state.params.clone();
        for (index, value) in residual_delta.iter().enumerate() {
            trial.theta[state.layout.residual.start + index] += h * value;
        }
        trial
    }

    fn mixed_shifted(
        state: &State,
        model: &JointModel<'_>,
        delta: &[f64],
        joint_h: f64,
        residual_delta: &[f64],
        residual_h: f64,
    ) -> Params {
        let mut trial = shifted(state, model, delta, joint_h);
        for (index, value) in residual_delta.iter().enumerate() {
            trial.theta[state.layout.residual.start + index] += residual_h * value;
        }
        trial
    }

    fn masked_delta(
        state: &State,
        model: &JointModel<'_>,
        delta: &[f64],
        groups: &[usize],
    ) -> Vec<f64> {
        let mut masked = delta.to_vec();
        for (index, value) in masked.iter_mut().enumerate() {
            let slot = match state.roles[model.globals[index]] {
                Role::None => 0,
                Role::Exposure(_) | Role::Wb(_) => 1,
                Role::Mode(_) => 2,
                Role::Clip => 3,
            };
            if !groups.contains(&slot) {
                *value = 0.0;
            }
        }
        masked
    }

    fn stage_blocks(problem: &Problem, options: &FitOptions) -> (Vec<BlockAcc>, Vec<Vec<f64>>) {
        let kinds: Vec<BlockKind> = STAGES[4]
            .blocks
            .iter()
            .copied()
            .filter(|kind| options.fit_residual || *kind != BlockKind::Residual)
            .filter(|kind| !is_response_kind(*kind))
            .collect();
        let blocks: Vec<BlockAcc> = kinds
            .iter()
            .map(|kind| {
                if *kind == BlockKind::Tone {
                    make_joint_tone_block(problem, STAGES[4].active)
                } else {
                    make_block(problem, *kind, STAGES[4].active)
                }
            })
            .collect();
        let penalties: Vec<Vec<f64>> = blocks
            .iter()
            .map(|block| block_penalty(problem, block))
            .collect();
        (blocks, penalties)
    }

    /// Full objective gradient, accumulated from the stage blocks.
    fn joint_gradient(state: &State, model: &JointModel<'_>, params: &Params) -> Vec<f64> {
        let (mut blocks, penalties) = stage_blocks(&state.problem, &state.options);
        state.problem.pass(
            params,
            STAGES[4].active,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
        );
        let mut joint_of = vec![u32::MAX; state.layout.total];
        for (index, global) in model.globals.iter().enumerate() {
            joint_of[*global] = index as u32;
        }
        let mut gradient = vec![0.0_f64; model.dim];
        for (index, block) in blocks.iter().enumerate() {
            let lambda = block_lambda(block, &state.lambdas);
            let values = block_gradients(
                &state.layout,
                &state.problem,
                params,
                &state.options,
                block,
                &penalties[index],
                lambda,
                &state.roles,
            );
            for (local, global) in block.params.iter().enumerate() {
                let joint = joint_of[*global];
                if joint != u32::MAX {
                    gradient[joint as usize] += values[local];
                }
            }
        }
        gradient
    }

    /// Second-order operator with the symmetrized sparse image and mixed correction, plus LM damping.
    fn corrected_apply(
        second: &JointModel<'_>,
        columns: &[Vec<f64>],
        indices: &[usize],
        damping: f64,
        v: &[f64],
        out: &mut [f64],
    ) {
        second.apply_undamped(v, out);
        for (column, index) in columns.iter().zip(indices) {
            let weight = v[*index];
            if weight != 0.0 {
                for (slot, value) in out.iter_mut().enumerate() {
                    *value += weight * column[slot];
                }
            }
        }
        for (column, index) in columns.iter().zip(indices) {
            out[*index] += crate::solve::dot(column, v);
        }
        for (slot, index) in indices.iter().enumerate() {
            let mut value = 0.0_f64;
            for (other, other_index) in indices.iter().enumerate() {
                let symmetric = 0.5 * (columns[other][*index] + columns[slot][*other_index]);
                value += symmetric * v[*other_index];
            }
            out[*index] -= value;
        }
        for (index, value) in out.iter_mut().enumerate() {
            *value += damping * second.data_diagonal[index].max(1e-12) * v[index];
        }
    }

    fn cold_certificate(state: &State, params: &Params) -> StationarityReport {
        let (mut blocks, penalties) = stage_blocks(&state.problem, &state.options);
        let pass = state.problem.pass_with_retained_rows(
            params,
            STAGES[4].active,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
            true,
            state.problem.samples.len() <= FULL_ROW_LIMIT,
        );
        let data_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        let mut warm: Option<Vec<f64>> = None;
        let mask = ResidualMask::from_samples(&pass.residual_samples);
        stationarity_bound(
            &state.layout,
            &state.problem,
            params,
            &state.options,
            &blocks,
            &penalties,
            &state.lambdas,
            &state.roles,
            &pass,
            data_scale,
            &mut warm,
            &mask,
            CertificateOrigin::FinalStage,
        )
    }

    fn reported_bound(report: &StationarityReport) -> f64 {
        match report.certificate {
            StationarityCertificate::CertifiedStationary { upper } => upper.get(),
            StationarityCertificate::CertifiedNonstationary { lower } => lower.get(),
            StationarityCertificate::Unresolved { .. } => f64::NAN,
        }
    }

    #[test]
    fn fold_one_stalled_joint_step_terms() {
        let state = fold_one_state();
        eprintln!(
            "fold1 state cost {:.12e} samples {} hessian-rows {} scale {:.6e} infeasible {}",
            state.cost,
            state.pass.active_samples,
            state.pass.hessian_rows,
            state.data_scale,
            state.pass.infeasible
        );
        let mut warm: Option<Vec<f64>> = None;
        let mask = ResidualMask::from_samples(&state.pass.residual_samples);
        let report = stationarity_bound(
            &state.layout,
            &state.problem,
            &state.params,
            &state.options,
            &state.blocks,
            &state.penalties,
            &state.lambdas,
            &state.roles,
            &state.pass,
            state.data_scale,
            &mut warm,
            &mask,
            CertificateOrigin::FinalStage,
        );
        eprintln!(
            "fold1 certificate bound {:.6e} nats verdict {:?}",
            reported_bound(&report),
            report.certificate
        );
        let residual_active = state
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Residual);
        for (damping, detailed) in [
            (8.61e-6, true),
            (2.583e-6, false),
            (1e-3, false),
            (1e-1, false),
        ] {
            let model = match JointModel::new(
                &state.layout,
                &state.problem,
                &state.params,
                &state.options,
                &state.blocks,
                &state.penalties,
                &state.lambdas,
                &state.roles,
                &state.pass,
                state.data_scale,
                true,
                false,
                &ResidualMask::from_samples(&state.pass.residual_samples),
            ) {
                Ok(model) => model,
                Err(failure) => {
                    eprintln!(
                        "fold1 damping {damping:.3e} joint model failed: {}",
                        failure.label()
                    );
                    continue;
                }
            };
            let solve = match JointSolve::new(&model, damping) {
                Ok(solve) => solve,
                Err(failure) => {
                    eprintln!(
                        "fold1 damping {damping:.3e} preconditioner failed: {}",
                        failure.label()
                    );
                    continue;
                }
            };
            let solution = match solve.solve(&model, 0.02, Some(STEP_RADIUS), None) {
                Ok(solution) => solution,
                Err(failure) => {
                    eprintln!(
                        "fold1 damping {damping:.3e} solve failed: {}",
                        failure.label()
                    );
                    continue;
                }
            };
            let diagonal = |values: &[f64]| {
                values
                    .iter()
                    .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
                        (low.min(*value), high.max(*value))
                    })
            };
            let (data_low, data_high) = diagonal(&model.data_diagonal);
            let (fixed_low, fixed_high) = diagonal(&model.fixed);
            let rhs_norm = crate::solve::dot(&model.rhs, &model.rhs).sqrt();
            let linear = crate::solve::dot(&model.rhs, &solution.delta);
            let model_curvature = crate::solve::dot(&solution.delta, &solution.curvature);
            let delta_max = solution
                .delta
                .iter()
                .fold(0.0_f64, |largest, value| largest.max(value.abs()));
            let mut step = vec![0.0_f64; state.layout.total];
            for (index, value) in solution.delta.iter().enumerate() {
                step[model.globals[index]] = *value;
            }
            let residual_delta = if residual_active {
                residual_step(
                    &state.pass,
                    &state.params.theta[state.layout.residual.clone()],
                    lam(&state.lambdas, BlockKind::Residual),
                    damping,
                    state.data_scale,
                    StepLimit::PerBlock,
                    &ResidualMask::from_samples(&state.pass.residual_samples),
                )
            } else {
                Vec::new()
            };
            let residual_max = residual_delta
                .iter()
                .fold(0.0_f64, |largest, value| largest.max(value.abs()));
            let full = trial_params(&state, &model, &solution.delta, &residual_delta);
            let (full_cost, full_infeasible) = state.objective(&full);
            let full_decrease = state.cost - full_cost;
            let mut residual_part = 0.0_f64;
            let mut cross_part = 0.0_f64;
            if residual_active {
                let effective: Vec<f64> = (0..RESIDUAL_COEFS)
                    .map(|index| {
                        full.theta[state.layout.residual.start + index]
                            - state.params.theta[state.layout.residual.start + index]
                    })
                    .collect();
                residual_part = residual_prediction(
                    &state.layout,
                    &state.pass,
                    &state.params,
                    &effective,
                    &state.lambdas,
                    state.data_scale,
                );
                cross_part = residual_cross(
                    &state.pass.coupled_rows,
                    &state.layout.residual,
                    model.robust,
                    &step,
                    &effective,
                    state.data_scale,
                );
            }
            let full_prediction = solution.prediction + residual_part - cross_part;
            let joint = trial_params(&state, &model, &solution.delta, &[]);
            let (joint_cost, joint_infeasible) = state.objective(&joint);
            let joint_decrease = state.cost - joint_cost;
            let joint_ratio = joint_decrease / solution.prediction;
            let implied_curvature = 2.0 * linear - 2.0 * joint_ratio * solution.prediction;
            eprintln!(
                "fold1 damping {damping:.3e} joint-solve dim {} outer {} iterations {} residual {:.3e} failure {:?} delta-max {delta_max:.3e} rhs-norm {rhs_norm:.6e}",
                model.dim,
                model.outer_count,
                solution.iterations,
                solution.relative_residual,
                solution.failure.map(SolveFailure::label),
            );
            eprintln!(
                "fold1 damping {damping:.3e} production prediction {full_prediction:.6e} joint {:.6e} residual {residual_part:.6e} cross {cross_part:.6e} decrease {full_decrease:.6e} ratio {:.6e} infeasible {full_infeasible} residual-delta-max {residual_max:.3e}",
                solution.prediction,
                full_decrease / full_prediction,
            );
            eprintln!(
                "fold1 damping {damping:.3e} joint-only linear {linear:.6e} model-curvature {model_curvature:.6e} prediction {:.6e} decrease {joint_decrease:.6e} ratio {joint_ratio:.6e} implied-curvature {implied_curvature:.6e} infeasible {joint_infeasible}",
                solution.prediction,
            );
            eprintln!(
                "fold1 damping {damping:.3e} damping-terms data-diagonal [{data_low:.6e}, {data_high:.6e}] fixed [{fixed_low:.6e}, {fixed_high:.6e}] damping-scale [{:.6e}, {:.6e}]",
                damping * data_low.max(1e-12),
                damping * data_high.max(1e-12),
            );
            for h in [1.0, 1e-1, 1e-2, 1e-3] {
                let (plus_cost, plus_infeasible) =
                    state.objective(&shifted(&state, &model, &solution.delta, h));
                let (minus_cost, minus_infeasible) =
                    state.objective(&shifted(&state, &model, &solution.delta, -h));
                let curvature = (plus_cost - 2.0 * state.cost + minus_cost) / (h * h);
                let slope = (plus_cost - minus_cost) / (2.0 * h);
                eprintln!(
                    "fold1 damping {damping:.3e} h {h:.1e} fd-curvature {curvature:.6e} fd-slope {slope:.6e} plus-infeasible {plus_infeasible} minus-infeasible {minus_infeasible}"
                );
            }
            if detailed {
                let mut q_gn = 0.0_f64;
                let mut q_robust = 0.0_f64;
                let mut q_domain = 0.0_f64;
                for row in &state.pass.coupled_rows {
                    let mut projected = [0.0_f64; 3];
                    let mut robust_projection = 0.0_f64;
                    let mut axis_projection = [0.0_f64; DOMAIN_AXES];
                    for (position, (column, derivative)) in row.columns.iter().enumerate() {
                        let value = step[*column as usize];
                        projected[0] += derivative[0] * value;
                        projected[1] += derivative[1] * value;
                        projected[2] += derivative[2] * value;
                        robust_projection += row.robust_terms[position] * value;
                        for (axis, total) in axis_projection.iter_mut().enumerate() {
                            *total += row.axis_terms[position][axis] * value;
                        }
                    }
                    q_gn += row.weight * crate::solve::dot(&projected, &projected);
                    q_robust += row.robust * robust_projection * robust_projection;
                    q_domain += penalty_pair(&row.penalty, &axis_projection, &axis_projection);
                }
                let q_fixed: f64 = solution
                    .delta
                    .iter()
                    .enumerate()
                    .map(|(index, value)| model.fixed[index] * value * value)
                    .sum();
                let q_penalty: f64 = model
                    .penalty
                    .iter()
                    .map(|(row, column, value)| {
                        value * solution.delta[*row as usize] * solution.delta[*column as usize]
                    })
                    .sum();
                let decomposed = q_fixed + q_penalty + q_gn + q_robust + q_domain;
                eprintln!(
                    "fold1 curvature-terms fixed {q_fixed:.6e} penalty {q_penalty:.6e} gn {q_gn:.6e} robust {q_robust:.6e} domain {q_domain:.6e} sum {decomposed:.6e} model {model_curvature:.6e} gap {:.3e}",
                    decomposed - model_curvature
                );
                let base_components = state.components(&state.params);
                for h in [1e-1, 1e-3] {
                    let plus = state.components(&shifted(&state, &model, &solution.delta, h));
                    let minus = state.components(&shifted(&state, &model, &solution.delta, -h));
                    let split: [f64; 4] = core::array::from_fn(|index| {
                        (plus[index] - 2.0 * base_components[index] + minus[index]) / (h * h)
                    });
                    eprintln!(
                        "fold1 fd-components h {h:.1e} pass-data-plus-barrier {:.6e} prior {:.6e} penalty-plus-identity {:.6e} residual {:.6e} total {:.6e}",
                        split[0],
                        split[1],
                        split[2],
                        split[3],
                        split[0] + split[1] + split[2] + split[3],
                    );
                }
                let mut share = [0.0_f64; 4];
                let mut largest = (0usize, 0.0_f64);
                for (index, value) in solution.delta.iter().enumerate() {
                    let global = model.globals[index];
                    let squared = value * value;
                    match state.roles[global] {
                        Role::None => share[0] += squared,
                        Role::Exposure(_) | Role::Wb(_) => share[1] += squared,
                        Role::Mode(_) => share[2] += squared,
                        Role::Clip => share[3] += squared,
                    }
                    if value.abs() > largest.1 {
                        largest = (global, value.abs());
                    }
                }
                let total_share = share.iter().sum::<f64>().max(1e-300);
                eprintln!(
                    "fold1 direction-share look {:.6e} image {:.6e} mode {:.6e} clip {:.6e} largest {:.6e} role {:?}",
                    share[0] / total_share,
                    share[1] / total_share,
                    share[2] / total_share,
                    share[3] / total_share,
                    largest.1,
                    state.roles[largest.0],
                );
                let second_model = match JointModel::new(
                    &state.layout,
                    &state.problem,
                    &state.params,
                    &state.options,
                    &state.blocks,
                    &state.penalties,
                    &state.lambdas,
                    &state.roles,
                    &state.pass,
                    state.data_scale,
                    true,
                    true,
                    &ResidualMask::from_samples(&state.pass.residual_samples),
                ) {
                    Ok(second) => {
                        let mut out = vec![0.0_f64; second.dim];
                        second.apply_undamped(&solution.delta, &mut out);
                        let q_second = crate::solve::dot(&solution.delta, &out);
                        eprintln!(
                            "fold1 second-model (analytic acceleration on top of gn+robust+barrier, not an exact Hessian) curvature {q_second:.6e} acceleration {:.6e}",
                            q_second - model_curvature
                        );
                        Some(second)
                    }
                    Err(failure) => {
                        eprintln!("fold1 second-model failed: {}", failure.label());
                        None
                    }
                };
                let look_only: &[usize] = &[0];
                let image_only: &[usize] = &[1];
                let mode_only: &[usize] = &[2];
                let clip_only: &[usize] = &[3];
                let look_image: &[usize] = &[0, 1];
                let groups: [(&str, &[usize]); 5] = [
                    ("look", look_only),
                    ("image", image_only),
                    ("mode", mode_only),
                    ("clip", clip_only),
                    ("look+image", look_image),
                ];
                let mut q_model_group = [0.0_f64; 5];
                let mut q_fd_group = [0.0_f64; 5];
                let mut q_second_group = [0.0_f64; 5];
                let mut slope_fd_group = [0.0_f64; 5];
                let mut linear_model_group = [0.0_f64; 5];
                for (slot, (label, members)) in groups.iter().enumerate() {
                    let masked = masked_delta(&state, &model, &solution.delta, members);
                    let mut model_out = vec![0.0_f64; model.dim];
                    model.apply_undamped(&masked, &mut model_out);
                    q_model_group[slot] = crate::solve::dot(&masked, &model_out);
                    linear_model_group[slot] = crate::solve::dot(&model.rhs, &masked);
                    if let Some(second) = &second_model {
                        let mut second_out = vec![0.0_f64; second.dim];
                        second.apply_undamped(&masked, &mut second_out);
                        q_second_group[slot] = crate::solve::dot(&masked, &second_out);
                    }
                    let h = 1e-3;
                    let plus = state.objective(&shifted(&state, &model, &masked, h)).0;
                    let minus = state.objective(&shifted(&state, &model, &masked, -h)).0;
                    q_fd_group[slot] = (plus - 2.0 * state.cost + minus) / (h * h);
                    slope_fd_group[slot] = (plus - minus) / (2.0 * h);
                    eprintln!(
                        "fold1 group-curvature {label} model {:.6e} fd {:.6e} second {:.6e} acceleration {:.6e} slope-fd {:.6e} linear-model {:.6e} slope-gap {:.3e}",
                        q_model_group[slot],
                        q_fd_group[slot],
                        q_second_group[slot],
                        q_second_group[slot] - q_model_group[slot],
                        slope_fd_group[slot],
                        linear_model_group[slot],
                        slope_fd_group[slot] + linear_model_group[slot],
                    );
                }
                let cross_model = 0.5 * (q_model_group[4] - q_model_group[0] - q_model_group[1]);
                let cross_fd = 0.5 * (q_fd_group[4] - q_fd_group[0] - q_fd_group[1]);
                let cross_second =
                    0.5 * (q_second_group[4] - q_second_group[0] - q_second_group[1]);
                eprintln!(
                    "fold1 look-image-cross model {cross_model:.6e} fd {cross_fd:.6e} second {cross_second:.6e} model-gap {:.6e} acceleration {:.6e}",
                    cross_fd - cross_model,
                    cross_second - cross_model,
                );
                let effective: Vec<f64> = if residual_active {
                    (0..RESIDUAL_COEFS)
                        .map(|index| {
                            full.theta[state.layout.residual.start + index]
                                - state.params.theta[state.layout.residual.start + index]
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let mut unpinned = state.params.clone();
                apply_step_unclamped(&mut unpinned, &step);
                for (index, value) in residual_delta.iter().enumerate() {
                    unpinned.theta[state.layout.residual.start + index] += value;
                }
                let unpinned_cost = state.objective(&unpinned).0;
                let pinned_cost = state.objective(&full).0;
                let residual_unpinned = residual_shifted(&state, &residual_delta, 1.0);
                let mut residual_pinned = residual_unpinned.clone();
                ResidualMask::from_samples(&state.pass.residual_samples)
                    .pin(&mut residual_pinned.theta[state.layout.residual.clone()]);
                let residual_unpinned_cost = state.objective(&residual_unpinned).0;
                let residual_pinned_cost = state.objective(&residual_pinned).0;
                let mut base_pinned = state.params.clone();
                ResidualMask::from_samples(&state.pass.residual_samples)
                    .pin(&mut base_pinned.theta[state.layout.residual.clone()]);
                let residual_range = state.layout.residual.clone();
                let base_pin_change = base_pinned.theta[residual_range.clone()]
                    .iter()
                    .zip(&state.params.theta[residual_range.clone()])
                    .fold(0.0_f64, |largest, (pinned, base)| {
                        largest.max((pinned - base).abs())
                    });
                let step_pin_change = residual_pinned.theta[residual_range.clone()]
                    .iter()
                    .zip(&residual_unpinned.theta[residual_range.clone()])
                    .fold(0.0_f64, |largest, (pinned, unpinned)| {
                        largest.max((pinned - unpinned).abs())
                    });
                eprintln!(
                    "fold1 pin-path base {:.12e} joint-only {joint_cost:.12e} joint+res-unpinned {unpinned_cost:.12e} joint+res-pinned {pinned_cost:.12e} residual-unpinned {residual_unpinned_cost:.12e} residual-pinned {residual_pinned_cost:.12e} base-pin-change {base_pin_change:.3e} step-pin-change {step_pin_change:.3e}",
                    state.cost
                );
                let ridge = 2.0 * lam(&state.lambdas, BlockKind::Residual);
                let identity = identity_weight(BlockKind::Residual);
                let penalty = residual_penalty_diagonal();
                let mut curvature = vec![0.0_f64; RESIDUAL_COEFS];
                let residuals = ResidualSamples::from_pass(&state.pass);
                residual_undamped_apply(
                    &residuals,
                    &effective,
                    &mut curvature,
                    &penalty,
                    ridge,
                    identity,
                    state.data_scale,
                );
                let q_residual = crate::solve::dot(&effective, &curvature);
                for h in [1.0, 1e-3] {
                    let (plus_cost, _) = state.objective(&residual_shifted(&state, &effective, h));
                    let (minus_cost, _) =
                        state.objective(&residual_shifted(&state, &effective, -h));
                    let slope = (plus_cost - minus_cost) / (2.0 * h);
                    let curvature_fd = (plus_cost - 2.0 * state.cost + minus_cost) / (h * h);
                    eprintln!(
                        "fold1 residual-fd h {h:.1e} slope {slope:.6e} curvature {curvature_fd:.6e} model-curvature {q_residual:.6e} model-prediction {residual_part:.6e}"
                    );
                }
                let hk = 1e-3;
                let pp = state
                    .objective(&mixed_shifted(
                        &state,
                        &model,
                        &solution.delta,
                        hk,
                        &effective,
                        hk,
                    ))
                    .0;
                let pm = state
                    .objective(&mixed_shifted(
                        &state,
                        &model,
                        &solution.delta,
                        hk,
                        &effective,
                        -hk,
                    ))
                    .0;
                let mp = state
                    .objective(&mixed_shifted(
                        &state,
                        &model,
                        &solution.delta,
                        -hk,
                        &effective,
                        hk,
                    ))
                    .0;
                let mm = state
                    .objective(&mixed_shifted(
                        &state,
                        &model,
                        &solution.delta,
                        -hk,
                        &effective,
                        -hk,
                    ))
                    .0;
                let cross_fd = (pp - pm - mp + mm) / (4.0 * hk * hk);
                eprintln!("fold1 cross-fd-central {cross_fd:.6e} model-cross {cross_part:.6e}");
                if let Some(second) = &second_model {
                    let h_image = 1e-4;
                    let delta_image = masked_delta(&state, &model, &solution.delta, &[1usize]);
                    let mut delta_q_single = 0.0_f64;
                    let mut delta_q_image = 0.0_f64;
                    let mut delta_h_columns: Vec<Vec<f64>> = Vec::new();
                    let mut delta_h_indices: Vec<usize> = Vec::new();
                    let mut image_missing: Vec<(usize, f64, f64, f64, f64)> = Vec::new();
                    for (index, global) in model.globals.iter().enumerate() {
                        if !matches!(state.roles[*global], Role::Exposure(_) | Role::Wb(_)) {
                            continue;
                        }
                        let mut plus = state.params.clone();
                        let mut minus = state.params.clone();
                        plus.theta[*global] += h_image;
                        minus.theta[*global] -= h_image;
                        let g_plus = joint_gradient(&state, &model, &plus);
                        let g_minus = joint_gradient(&state, &model, &minus);
                        let true_col: Vec<f64> = g_plus
                            .iter()
                            .zip(&g_minus)
                            .map(|(p, m)| (p - m) / (2.0 * h_image))
                            .collect();
                        let mut unit = vec![0.0_f64; model.dim];
                        unit[index] = 1.0;
                        let mut model_col = vec![0.0_f64; model.dim];
                        second.apply_undamped(&unit, &mut model_col);
                        let delta_h_col: Vec<f64> = true_col
                            .iter()
                            .zip(&model_col)
                            .map(|(truth, model)| truth - model)
                            .collect();
                        delta_h_columns.push(delta_h_col.clone());
                        delta_h_indices.push(index);
                        let single = crate::solve::dot(&solution.delta, &delta_h_col);
                        let image = crate::solve::dot(&delta_image, &delta_h_col);
                        let weight = solution.delta[index];
                        delta_q_single += weight * single;
                        delta_q_image += weight * image;
                        image_missing.push((
                            index,
                            weight,
                            single,
                            true_col[index],
                            model_col[index],
                        ));
                    }
                    let delta_q = 2.0 * delta_q_single - delta_q_image;
                    let mut out = vec![0.0_f64; model.dim];
                    second.apply_undamped(&solution.delta, &mut out);
                    let q_second = crate::solve::dot(&solution.delta, &out);
                    let q_corrected = q_second + delta_q;
                    for (index, weight, single, true_diagonal, model_diagonal) in &image_missing {
                        eprintln!(
                            "fold1 image-column joint {index} role {:?} delta {weight:.6e} delta-h-single {single:.6e} true-diagonal {true_diagonal:.6e} second-diagonal {model_diagonal:.6e}",
                            state.roles[model.globals[*index]]
                        );
                    }
                    let joint_prediction_corrected = linear - 0.5 * q_corrected;
                    eprintln!(
                        "fold1 corrected joint-curvature {q_corrected:.6e} model {model_curvature:.6e} second {q_second:.6e} delta-q {delta_q:.6e} single {delta_q_single:.6e} image {delta_q_image:.6e} prediction {joint_prediction_corrected:.6e} decrease {joint_decrease:.6e} ratio {:.6e}",
                        joint_decrease / joint_prediction_corrected
                    );
                    for damping in [1e-2, 1e-1] {
                        let old = JointSolve::new(&model, damping)
                            .and_then(|solve| solve.solve(&model, 1e-4, None, None));
                        let mut old_decrease = f64::NAN;
                        let mut old_ok = false;
                        if let Ok(old) = &old {
                            let old_raw_max = old
                                .delta
                                .iter()
                                .fold(0.0_f64, |largest, value| largest.max(value.abs()));
                            let old_clamp = if old_raw_max > STEP_RADIUS {
                                STEP_RADIUS / old_raw_max
                            } else {
                                1.0
                            };
                            let mut old_delta = old.delta.clone();
                            clamp_values(&mut old_delta, STEP_RADIUS);
                            let trial = trial_params(&state, &model, &old_delta, &[]);
                            let (cost, infeasible) = state.objective(&trial);
                            old_decrease = state.cost - cost;
                            old_ok = old.failure.is_none() && old.relative_residual <= 1e-4;
                            let stationarity = cold_certificate(&state, &trial);
                            eprintln!(
                                "fold1 trial old-gn damping {damping:.3e} solver joint-schur explicit-residual {:.3e} failure {:?} raw-max {old_raw_max:.3e} clamp-scale {old_clamp:.3e} decrease {old_decrease:.6e} stationarity-scalar {:.6e} threshold-pass {} infeasible {infeasible}",
                                old.relative_residual,
                                old.failure.map(SolveFailure::label),
                                reported_bound(&stationarity),
                                stationarity.certificate.is_certified_stationary(),
                            );
                        }
                        let diagonal: Vec<f64> = (0..model.dim)
                            .map(|index| {
                                second.data_diagonal[index].max(1e-12) * (1.0 + damping)
                                    + second.fixed[index]
                            })
                            .collect();
                        let mut probe_u = vec![0.0_f64; model.dim];
                        let mut probe_v = vec![0.0_f64; model.dim];
                        for (index, value) in probe_u.iter_mut().enumerate() {
                            *value = ((index * 37 + 11) % 101) as f64 / 101.0 - 0.5;
                        }
                        for (index, value) in probe_v.iter_mut().enumerate() {
                            *value = ((index * 53 + 7) % 97) as f64 / 97.0 - 0.5;
                        }
                        let mut apply_u = vec![0.0_f64; model.dim];
                        let mut apply_v = vec![0.0_f64; model.dim];
                        corrected_apply(
                            second,
                            &delta_h_columns,
                            &delta_h_indices,
                            damping,
                            &probe_u,
                            &mut apply_u,
                        );
                        corrected_apply(
                            second,
                            &delta_h_columns,
                            &delta_h_indices,
                            damping,
                            &probe_v,
                            &mut apply_v,
                        );
                        let bilinear_left = crate::solve::dot(&probe_u, &apply_v);
                        let bilinear_right = crate::solve::dot(&probe_v, &apply_u);
                        eprintln!(
                            "fold1 corrected-operator symmetry damping {damping:.3e} left {bilinear_left:.9e} right {bilinear_right:.9e} gap {:.3e}",
                            (bilinear_left - bilinear_right).abs()
                                / bilinear_left.abs().max(1e-300)
                        );
                        let mut delta = vec![0.0_f64; model.dim];
                        let failing = std::cell::RefCell::new(None::<Vec<f64>>);
                        let failing_curvature = std::cell::Cell::new(f64::NAN);
                        let failing_finite = std::cell::Cell::new(true);
                        let report = crate::solve::conjugate_gradient_preconditioned(
                            model.dim,
                            |v: &[f64], out: &mut [f64]| {
                                corrected_apply(
                                    second,
                                    &delta_h_columns,
                                    &delta_h_indices,
                                    damping,
                                    v,
                                    out,
                                );
                                let value = crate::solve::dot(v, out);
                                if !value.is_finite() || value <= 0.0 {
                                    failing_curvature.set(value);
                                    failing_finite.set(out.iter().all(|entry| entry.is_finite()));
                                    *failing.borrow_mut() = Some(v.to_vec());
                                }
                            },
                            |residual: &[f64], z: &mut [f64]| {
                                for index in 0..model.dim {
                                    z[index] = residual[index] / diagonal[index].max(1e-12);
                                }
                            },
                            &model.rhs,
                            &mut delta,
                            4096,
                            1e-4,
                        );
                        let mut check = vec![0.0_f64; model.dim];
                        corrected_apply(
                            second,
                            &delta_h_columns,
                            &delta_h_indices,
                            damping,
                            &delta,
                            &mut check,
                        );
                        let error: f64 = check
                            .iter()
                            .zip(&model.rhs)
                            .map(|(lhs, rhs)| (lhs - rhs) * (lhs - rhs))
                            .sum::<f64>()
                            .sqrt();
                        let scale: f64 = model
                            .rhs
                            .iter()
                            .map(|value| value * value)
                            .sum::<f64>()
                            .sqrt();
                        let relative = error / scale.max(1e-300);
                        let raw_max = delta
                            .iter()
                            .fold(0.0_f64, |largest, value| largest.max(value.abs()));
                        let clamp_scale = if raw_max > STEP_RADIUS {
                            STEP_RADIUS / raw_max
                        } else {
                            1.0
                        };
                        let failing = failing.into_inner();
                        let failing_curvature = failing_curvature.get();
                        let failing_finite = failing_finite.get();
                        let failing_norm = failing.as_ref().map(|v| crate::solve::dot(v, v).sqrt());
                        let failing_max = failing.as_ref().map(|v| {
                            v.iter()
                                .fold(0.0_f64, |largest, value| largest.max(value.abs()))
                        });
                        let failing_normalized = failing.as_ref().map(|v| {
                            let norm_squared = crate::solve::dot(v, v);
                            if norm_squared > 0.0 {
                                failing_curvature / norm_squared
                            } else {
                                f64::NAN
                            }
                        });
                        let failing_damping = failing.as_ref().map(|v| {
                            let norm_squared = crate::solve::dot(v, v);
                            if norm_squared > 0.0 {
                                let mut total = 0.0_f64;
                                for (index, value) in v.iter().enumerate() {
                                    total += second.data_diagonal[index].max(1e-12) * value * value;
                                }
                                damping * total / norm_squared
                            } else {
                                f64::NAN
                            }
                        });
                        clamp_values(&mut delta, STEP_RADIUS);
                        let trial = trial_params(&state, &model, &delta, &[]);
                        let (cost, infeasible) = state.objective(&trial);
                        let decrease = state.cost - cost;
                        let stationarity = cold_certificate(&state, &trial);
                        let ranked = relative <= 1e-4 && old_ok;
                        eprintln!(
                            "fold1 trial corrected damping {damping:.3e} solver cg-jacobi iterations {} positive-curvature {} failing-curvature {failing_curvature:.6e} failing-finite {failing_finite} failing-norm {failing_norm:?} failing-max {failing_max:?} failing-normalized {failing_normalized:?} failing-damping {failing_damping:?} explicit-residual {relative:.3e} raw-max {raw_max:.3e} clamp-scale {clamp_scale:.3e} decrease {decrease:.6e} stationarity-scalar {:.6e} threshold-pass {} ranked {ranked} infeasible {infeasible}",
                            report.iterations,
                            report.positive_curvature,
                            reported_bound(&stationarity),
                            stationarity.certificate.is_certified_stationary(),
                        );
                        eprintln!(
                            "fold1 ranking damping {damping:.3e} ranked {ranked} corrected-decrease {decrease:.6e} old-decrease {old_decrease:.6e}"
                        );
                    }
                    if residual_active {
                        let mut cross_tensor = 0.0_f64;
                        if state.pass.coupled_rows.len() == state.pass.residual_samples.len() {
                            for (row, sample) in state
                                .pass
                                .coupled_rows
                                .iter()
                                .zip(&state.pass.residual_samples)
                            {
                                if row.residual_columns.is_empty() {
                                    continue;
                                }
                                let mut dl_joint = [0.0_f64; 9];
                                for (position, (column, _)) in row.columns.iter().enumerate() {
                                    let value = step[*column as usize];
                                    if let Some(layer) = row.layers[position] {
                                        let weights = row.layer_weights[position];
                                        for (slot, weight) in
                                            dl_joint.iter_mut().take(3).zip(weights)
                                        {
                                            *slot += weight * value;
                                        }
                                        if layer.index() >= 3 {
                                            dl_joint[layer.index()] += weights[3] * value;
                                        }
                                    }
                                }
                                let mut dl_residual = [0.0_f64; 9];
                                for (m, node) in sample.nodes.iter().enumerate() {
                                    let weight = sample.weights[m];
                                    for (channel, slot) in
                                        dl_residual.iter_mut().skip(6).enumerate()
                                    {
                                        *slot += weight * effective[*node as usize * 3 + channel];
                                    }
                                }
                                let mut value = 0.0_f64;
                                for (k, left) in dl_joint.iter().enumerate() {
                                    let mut row_sum = 0.0_f64;
                                    for (l, right) in dl_residual.iter().enumerate() {
                                        row_sum += row.second[k * 9 + l] * right;
                                    }
                                    value += left * row_sum;
                                }
                                cross_tensor += value;
                            }
                        } else {
                            eprintln!(
                                "fold1 residual-cross-tensor skipped rows {} residual samples {}",
                                state.pass.coupled_rows.len(),
                                state.pass.residual_samples.len()
                            );
                        }
                        eprintln!(
                            "fold1 residual-cross-tensor {cross_tensor:.6e} model-cross {cross_part:.6e}"
                        );
                        for h in [1.0, 1e-1, 1e-2] {
                            let mut plus = state.params.clone();
                            let mut minus = state.params.clone();
                            for (index, value) in solution.delta.iter().enumerate() {
                                plus.theta[model.globals[index]] += h * value;
                                minus.theta[model.globals[index]] -= h * value;
                            }
                            let (mut blocks_plus, _) = stage_blocks(&state.problem, &state.options);
                            let (mut blocks_minus, _) =
                                stage_blocks(&state.problem, &state.options);
                            let pass_plus = state.problem.pass(
                                &plus,
                                STAGES[4].active,
                                &mut blocks_plus,
                                false,
                                false,
                                STAGES[4].neutral,
                                IntentFilter::NativeOnly,
                            );
                            let pass_minus = state.problem.pass(
                                &minus,
                                STAGES[4].active,
                                &mut blocks_minus,
                                false,
                                false,
                                STAGES[4].neutral,
                                IntentFilter::NativeOnly,
                            );
                            let difference: f64 = (0..RESIDUAL_COEFS)
                                .map(|index| {
                                    effective[index]
                                        * (pass_plus.residual_gradient[index]
                                            - pass_minus.residual_gradient[index])
                                })
                                .sum();
                            let cross_gradient_fd = -difference / (2.0 * h);
                            let full_prediction_corrected =
                                (linear - 0.5 * q_corrected) + residual_part - cross_gradient_fd;
                            eprintln!(
                                "fold1 residual-cross-gradient-fd h {h:.1e} cross {cross_gradient_fd:.6e} model-cross {cross_part:.6e} tensor {cross_tensor:.6e} motion-implied {:.6e} full-prediction-corrected {full_prediction_corrected:.6e} full-ratio {:.6e}",
                                cross_gradient_fd - (cross_part + cross_tensor),
                                full_decrease / full_prediction_corrected
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Lifecycle regressions: stationary steps, held residual coefficients and checkpoint history.
#[cfg(all(test, feature = "synth"))]
mod lifecycle_tests {
    use super::*;

    struct Fixture {
        problem: Problem,
        options: FitOptions,
        params: Params,
        roles: Vec<Role>,
        lambdas: StageLambdas,
        blocks: Vec<BlockAcc>,
        penalties: Vec<Vec<f64>>,
        pass: PassOutput,
    }

    impl Fixture {
        fn rebuild(&mut self) {
            for block in &mut self.blocks {
                block.reset();
            }
            self.pass = self.problem.pass_with_retained_analytic_rows(
                &self.params,
                ActiveColumns::ALL,
                &mut self.blocks,
                false,
                false,
                STAGES[4].neutral,
                IntentFilter::NativeOnly,
                crate::problem::HessianRows::All,
            );
        }

        fn cost(&self) -> f64 {
            self.pass.cost
                + total_cost(
                    &self.problem,
                    &self.params,
                    &self.blocks,
                    &self.penalties,
                    &self.lambdas,
                    &self.options,
                )
        }

        fn model(&self) -> JointModel<'_> {
            let mask = ResidualMask::from_samples(&self.pass.residual_samples);
            JointModel::new(
                &self.problem.layout,
                &self.problem,
                &self.params,
                &self.options,
                &self.blocks,
                &self.penalties,
                &self.lambdas,
                &self.roles,
                &self.pass,
                self.pass.active_samples.max(1) as f64 / self.pass.hessian_rows.max(1) as f64,
                false,
                false,
                &mask,
            )
            .expect("joint model")
        }
    }

    fn fixture(images: usize, samples: usize, fit_residual: bool, seed: u64) -> Fixture {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed,
            images,
            samples_per_image: samples,
            noise_ucs: 0.5,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            seed,
            hessian_samples: usize::MAX,
            run_gcv: false,
            fit_residual,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = problem.layout.clone();
        let params = initial_params(&problem, &options);
        let roles = prior_roles(&problem, &layout);
        let lambdas = StageLambdas {
            tone: 0.7,
            residual: 0.4,
            ..StageLambdas::default()
        };
        let (_, mut blocks, penalties) = stage_blocks(&STAGES[4], &problem, &options);
        let pass = problem.pass_with_retained_analytic_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
            crate::problem::HessianRows::All,
        );
        Fixture {
            problem,
            options,
            params,
            roles,
            lambdas,
            blocks,
            penalties,
            pass,
        }
    }

    fn run_step(
        f: &Fixture,
        params: &mut Params,
        mask: &ResidualMask,
        residual_active: bool,
    ) -> FinalOutcome {
        let mut radius = None;
        let mut positive_radius = None;
        let mut evaluations = 0usize;
        let mut sample_evaluations = SampleEvaluations::default();
        run_step_with(
            f,
            params,
            mask,
            residual_active,
            &f.options,
            &mut radius,
            &mut positive_radius,
            &mut evaluations,
            &mut sample_evaluations,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_step_with(
        f: &Fixture,
        params: &mut Params,
        mask: &ResidualMask,
        residual_active: bool,
        options: &FitOptions,
        radius: &mut Option<crate::TrustRadius>,
        positive_radius: &mut Option<crate::TrustRadius>,
        evaluations: &mut usize,
        sample_evaluations: &mut SampleEvaluations,
    ) -> FinalOutcome {
        let mut gradient_scale = None;
        let mut scratch = FinalScratch::default();
        let mut cert_warm = None;
        final_stage_step(
            &f.problem.layout,
            &f.problem,
            &f.problem,
            &STAGES[4],
            options,
            params,
            &f.blocks,
            &f.penalties,
            &f.lambdas,
            &f.roles,
            &f.pass,
            f.pass.active_samples.max(1) as f64 / f.pass.hessian_rows.max(1) as f64,
            f.cost(),
            radius,
            positive_radius,
            &mut StepMemory::default(),
            &mut StepTrace::default(),
            &mut gradient_scale,
            evaluations,
            sample_evaluations,
            f.problem.samples.len(),
            4,
            0,
            0,
            &mut scratch,
            &mut cert_warm,
            mask,
            residual_active,
        )
    }

    fn initial_radius(f: &Fixture) -> crate::TrustRadius {
        let model = f.model();
        let mut scratch = FinalScratch::default();
        AnalyticModel::new(&model, &f.pass, &f.params, model.residual_data_scale)
            .expect("analytic model")
            .prepare(&mut scratch)
            .expect("analytic workspace");
        JointSolve::new(&model, 0.0)
            .expect("preconditioner factorization")
            .precondition_coupled(
                &model,
                &scratch.gradient,
                &mut scratch.preconditioned_gradient,
                &mut scratch.coupled,
            )
            .expect("preconditioned gradient");
        let initial = libm::sqrt(crate::solve::dot(
            &scratch.gradient,
            &scratch.preconditioned_gradient,
        ));
        crate::TrustRadius::checked(initial.max(1.0)).expect("initial radius")
    }

    fn freeze_stationary(f: &mut Fixture) {
        f.problem.samples.clear();
        f.problem.hessian.clear();
        f.params = initial_params(&f.problem, &f.options);
        for index in 0..f.problem.layout.images.start {
            f.params.theta[index] = f.problem.layout.identity_mean(index);
        }
        // The tone prior is centered on the colorimetric tone, whose coordinates are not
        // zero, so a tone smoothness penalty has a nonzero gradient there. The fixture
        // freezes the prior-only objective, whose stationary point is the prior center.
        f.lambdas.tone = 0.0;
        let (a, b) = f.options.sigma_prior;
        let root = 0.5 * libm::log(b / a);
        for index in 0..f.problem.contributors.len() {
            f.params.theta[f.problem.layout.sigma_of(index)] = root;
        }
        f.rebuild();
    }

    fn perturb(f: &mut Fixture) {
        f.params.theta[f.problem.layout.tone_c0] += 0.7;
        f.params.theta[f.problem.layout.image(0).start] += 0.4;
        f.params.theta[f.problem.layout.clip] += 0.02;
        f.rebuild();
    }

    /// `B = diag(1e8, 1e-4)`, `rhs = (1, 1e-3)` and an identity preconditioner: the
    /// directional lower bound is ~5e-9 while the energy is ~5e-3.
    fn anisotropic(f: &Fixture) -> JointModel<'_> {
        let mut model = f.model();
        let dim = model.dim;
        model.rows.clear();
        for image in &mut model.images {
            image.clear();
        }
        model.border_count = 0;
        model.residual_start = dim;
        model.residual_count = 0;
        model.residual_local_of.clear();
        model.penalty.clear();
        model.penalty_diagonal = vec![0.0; dim];
        model.data_diagonal = vec![0.0; dim];
        model.outer_border.clear();
        model.border_data.clear();
        model.image_width = 1;
        model.rhs = vec![0.0; dim];
        model.rhs[0] = 1.0;
        model.rhs[1] = 1.0e-3;
        model.fixed = vec![1.0; dim];
        model.fixed[0] = 1.0e8;
        model.fixed[1] = 1.0e-4;
        model.floor = model.fixed.clone();
        model.outer_count = dim;
        model.groups = vec![JointGroup {
            start: 0,
            matrix: vec![1.0 - 1.0e8, 0.0, 0.0, 1.0 - 1.0e-4],
        }];
        model
    }

    #[test]
    fn exhausted_constrained_certificate_keeps_decrement_interval() {
        let f = fixture(1, 8, true, 0x51ae);
        let mut model = anisotropic(&f);
        for value in &mut model.rhs {
            *value *= 0.1;
        }
        model.groups.push(JointGroup {
            start: 2,
            matrix: vec![0.0; 4],
        });
        model.exposure_gauge =
            ExposureGauge::new(vec![vec![(2, 1.0), (3, 1.0)]], model.dim).expect("gauge");
        model.exposure_feasible = true;
        let solve = JointSolve::new(&model, 0.0).expect("factor");
        let mut warm = None;
        let report = certified_bound_with_work_limit(
            &model,
            &solve,
            &mut warm,
            CertificateOrigin::FinalStage,
            1,
        );
        let bounds = report.bounds.expect("partial decrement interval");
        let exact = 0.5 * (0.1 * 0.1 / 1e8 + 1e-4 * 1e-4 / 1e-4);
        assert!(bounds.lower.get() <= exact && bounds.upper.get() >= exact * (1.0 - 1e-12));
        assert!(report.certificate.is_certified_stationary());
        assert!(warm.is_some());
        let next = certified_bound_with_work_limit(
            &model,
            &solve,
            &mut warm,
            CertificateOrigin::FinalStage,
            1,
        );
        assert!(next.certificate.is_certified_stationary());

        for value in &mut model.rhs {
            *value *= 10.0;
        }
        let mut warm = None;
        let report = certified_bound_with_work_limit(
            &model,
            &solve,
            &mut warm,
            CertificateOrigin::FinalStage,
            1,
        );
        let bounds = report.bounds.expect("partial decrement interval");
        assert!(bounds.lower.get() < STATIONARY_DECREMENT_NATS);
        assert!(bounds.upper.get() > STATIONARY_DECREMENT_NATS);
        assert!(matches!(
            report.certificate,
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::WorkLimit
            }
        ));
    }

    #[test]
    fn anisotropic_lower_bound_does_not_certify_stationarity() {
        let f = fixture(1, 8, true, 0x51ae);
        let model = anisotropic(&f);
        let solve = JointSolve::new(&model, 0.0).expect("anisotropic factor");
        let directional = solve.energy_lower_bound(&model);
        assert!(
            directional <= STATIONARY_DECREMENT_NATS,
            "the directional lower bound is not the discriminating case: {directional}"
        );
        let mut warm = None;
        let report = certified_bound(&model, &solve, &mut warm, CertificateOrigin::FinalStage);
        match report.certificate {
            StationarityCertificate::CertifiedNonstationary { lower } => assert!(
                lower.get() > STATIONARY_DECREMENT_NATS,
                "the certificate did not separate the lower bound from the energy"
            ),
            other => panic!("anisotropic state was certified: {other:?}"),
        }
        let mut decision_warm = None;
        assert!(
            certified_stationary(&model, &mut decision_warm)
                .expect("certificate capture")
                .is_none(),
            "a small directional lower bound accepted a nonstationary state"
        );
    }

    #[test]
    fn plateau_history_keeps_signed_objective_values() {
        let f = fixture(1, 8, true, 0x51af);
        let objective = plateau_objective(&f.problem, &f.params, &f.lambdas, 4, &f.options);
        let state = checkpoint_state(
            &f.problem,
            &f.params,
            f.lambdas,
            4,
            0,
            1e-3,
            &f.options,
            &ResidualMask::empty(),
            &[-2.0, -1.5, -1.0, -0.5, 0.0],
            false,
        );
        assert_eq!(
            resume_history(&state, &objective),
            vec![-2.0, -1.5, -1.0, -0.5, 0.0],
            "a negative objective value was rejected"
        );
    }

    #[test]
    fn stationary_linearization_keeps_a_non_increasing_state() {
        let mut f = fixture(2, 8, true, 0x51a7);
        freeze_stationary(&mut f);
        let mask = ResidualMask::from_samples(&f.pass.residual_samples);
        let mut params = f.params.clone();
        let before = params.theta.clone();
        let outcome = run_step(&f, &mut params, &mask, true);
        assert!(
            matches!(outcome, FinalOutcome::Stationary(_)),
            "a prior-only stationary objective was not stationary"
        );
        assert_eq!(
            params.theta, before,
            "the stationary step changed the state"
        );
    }

    #[test]
    fn data_linearization_is_not_reported_stationary() {
        let mut f = fixture(2, 8, true, 0x51a8);
        perturb(&mut f);
        let mask = ResidualMask::from_samples(&f.pass.residual_samples);
        let mut params = f.params.clone();
        let before = params.theta.clone();
        match run_step(&f, &mut params, &mask, true) {
            FinalOutcome::Stationary(_) => panic!("a data gradient was reported stationary"),
            FinalOutcome::Accepted(_) => {
                assert_ne!(
                    params.theta, before,
                    "an accepted step did not move the state"
                )
            }
            FinalOutcome::Budget
            | FinalOutcome::Stalled
            | FinalOutcome::SigmaRefresh
            | FinalOutcome::Unresolved(_)
            | FinalOutcome::Endpoint(_) => {}
        }
    }

    #[test]
    fn held_residual_coefficients_survive_a_step_without_the_residual_block() {
        let mut f = fixture(2, 8, false, 0x51a9);
        let range = f.problem.layout.residual.clone();
        for (offset, value) in f.params.theta[range.clone()].iter_mut().enumerate() {
            *value = 0.05 * (1 + offset % 4) as f64;
        }
        perturb(&mut f);
        assert!(
            !f.blocks
                .iter()
                .any(|block| block.kind == BlockKind::Residual),
            "the fixture fitted the residual block"
        );
        let mask = ResidualMask::empty();
        let mut params = f.params.clone();
        let before = params.theta[range.clone()].to_vec();
        let outcome = run_step(&f, &mut params, &mask, false);
        assert_eq!(
            &params.theta[range],
            before.as_slice(),
            "a held residual coefficient changed"
        );
        assert!(
            matches!(outcome, FinalOutcome::Accepted(_)),
            "the held-residual step did not take a normal step"
        );
    }

    #[test]
    fn recertification_rejects_an_infeasible_objective() {
        let mut f = fixture(1, 8, true, 0x51aa);
        f.params.theta[f.problem.layout.tone_c0] = 1.0e6;
        let mut evaluations = 0usize;
        let mut sample_evaluations = SampleEvaluations::default();
        let mut warm = None;
        let mut operator_rows = 0usize;
        let mask = ResidualMask::empty();
        let report = recertify_native(
            &f.problem,
            &mut f.params,
            &f.options,
            &f.lambdas,
            HessianRows::All,
            &mut evaluations,
            &mut sample_evaluations,
            &mut warm,
            &mut operator_rows,
            &mask,
            None,
        );
        assert_eq!(report.origin, CertificateOrigin::PostFitRecertification);
        assert_eq!(
            report.certificate,
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::InvalidObjective,
            }
        );
    }

    #[test]
    fn recertification_rejects_a_nonfinite_objective() {
        let mut f = fixture(1, 8, true, 0x51ab);
        f.params.theta[f.problem.layout.sigma_of(0)] = -1000.0;
        let mut evaluations = 0usize;
        let mut sample_evaluations = SampleEvaluations::default();
        let mut warm = None;
        let mut operator_rows = 0usize;
        let mask = ResidualMask::empty();
        let report = recertify_native(
            &f.problem,
            &mut f.params,
            &f.options,
            &f.lambdas,
            HessianRows::All,
            &mut evaluations,
            &mut sample_evaluations,
            &mut warm,
            &mut operator_rows,
            &mask,
            None,
        );
        assert_eq!(
            report.certificate,
            StationarityCertificate::Unresolved {
                termination: CertificateTermination::InvalidObjective,
            }
        );
    }

    #[test]
    fn obsolete_generations_are_not_resumed() {
        let f = fixture(1, 8, true, 0x51ad);
        let mut state = checkpoint_state(
            &f.problem,
            &f.params,
            f.lambdas,
            4,
            0,
            1e-3,
            &f.options,
            &ResidualMask::empty(),
            &[],
            false,
        );
        assert_eq!(state.generation, FitStateGeneration::CURRENT);
        assert!(current_resume(Some(&state)).is_some());
        for obsolete in [
            FitStateGeneration::default(),
            FitStateGeneration(9),
            FitStateGeneration(12),
            FitStateGeneration(14),
            FitStateGeneration(15),
        ] {
            state.generation = obsolete;
            assert!(current_resume(Some(&state)).is_none());
        }
    }

    #[test]
    fn checkpoint_history_resumes_only_under_the_same_objective() {
        let f = fixture(1, 8, true, 0x51ac);
        let objective = plateau_objective(&f.problem, &f.params, &f.lambdas, 4, &f.options);
        let state = checkpoint_state(
            &f.problem,
            &f.params,
            f.lambdas,
            4,
            7,
            1e-3,
            &f.options,
            &ResidualMask::empty(),
            &[10.0, 9.0, 8.0, 7.0, 6.0, 5.0],
            true,
        );
        assert_eq!(state.plateau.len(), PLATEAU_SAMPLES);
        assert!(
            state.plateau.pending,
            "the checkpoint lost the pending accepted sample"
        );
        assert_eq!(
            state.plateau.samples().first().map(|sample| sample.get()),
            Some(9.0),
            "the checkpoint kept more than the last five samples"
        );
        assert_eq!(
            resume_history(&state, &objective),
            vec![9.0, 8.0, 7.0, 6.0, 5.0],
            "a checkpoint did not resume its own history"
        );

        let resumed = plateau_objective(&f.problem, &f.params, &state.lambdas, 4, &f.options);
        assert!(
            state.plateau.compatible(&resumed),
            "a checkpoint did not resume its own history"
        );

        let changed = FitOptions {
            fit_residual: false,
            ..f.options
        };
        let changed_objective = plateau_objective(&f.problem, &f.params, &f.lambdas, 4, &changed);
        assert!(
            resume_history(&state, &changed_objective).is_empty(),
            "history crossed a residual-block change"
        );

        let mut moved = f.params.clone();
        moved.theta[f.problem.layout.sigma_of(0)] += 0.5;
        let moved_objective = plateau_objective(&f.problem, &moved, &f.lambdas, 4, &f.options);
        assert!(
            resume_history(&state, &moved_objective).is_empty(),
            "history crossed a sigma change"
        );

        let other_stage = plateau_objective(&f.problem, &f.params, &f.lambdas, 3, &f.options);
        assert!(
            resume_history(&state, &other_stage).is_empty(),
            "history crossed a stage change"
        );
    }

    #[test]
    fn objective_pick_prefers_the_lower_realized_objective() {
        let analytic = RealizedCandidate {
            step: AppliedStep::TrustRegion,
            cost: 10.0,
            feasible: true,
        };
        let positive = RealizedCandidate {
            step: AppliedStep::Positive,
            cost: 9.0,
            feasible: true,
        };
        let cost = 20.0;
        assert_eq!(
            objective_pick(cost, Some(analytic), Some(positive)),
            Some(AppliedStep::Positive)
        );
        assert_eq!(
            objective_pick(
                cost,
                Some(analytic),
                Some(RealizedCandidate {
                    cost: 10.0,
                    ..positive
                })
            ),
            Some(AppliedStep::TrustRegion),
            "an objective tie did not keep the analytic candidate"
        );
        assert_eq!(
            objective_pick(
                cost,
                Some(analytic),
                Some(RealizedCandidate {
                    cost: 8.0,
                    feasible: false,
                    ..positive
                })
            ),
            Some(AppliedStep::TrustRegion),
            "an infeasible positive candidate displaced the analytic candidate"
        );
        assert_eq!(
            objective_pick(
                cost,
                Some(RealizedCandidate {
                    cost: f64::NAN,
                    ..analytic
                }),
                Some(positive)
            ),
            Some(AppliedStep::Positive),
            "a non-finite analytic decrease beat a finite positive decrease"
        );
        assert_eq!(
            objective_pick(
                cost,
                Some(analytic),
                Some(RealizedCandidate {
                    cost: f64::NAN,
                    ..positive
                })
            ),
            Some(AppliedStep::TrustRegion),
            "a non-finite positive decrease beat a finite analytic decrease"
        );
        assert_eq!(
            objective_pick(cost, None, Some(positive)),
            Some(AppliedStep::Positive)
        );
        assert_eq!(
            objective_pick(cost, Some(analytic), None),
            Some(AppliedStep::TrustRegion)
        );
        assert_eq!(objective_pick(cost, None, None), None);
    }

    #[test]
    fn applied_step_is_the_lower_objective_candidate() {
        let seeds = [0x51a8u64, 0x51a9, 0x51aa, 0x51ab, 0x51ac, 0x51ad];
        let perturbations = [
            (0.7, 0.4, 0.02),
            (1.0, 0.6, 0.03),
            (1.3, 0.8, 0.04),
            (0.4, 0.2, 0.01),
            (1.6, 0.9, 0.045),
        ];
        let mut found = None;
        'search: for seed in seeds {
            for (tone, image, clip) in perturbations {
                let mut f = fixture(2, 8, true, seed);
                f.params.theta[f.problem.layout.tone_c0] += tone;
                f.params.theta[f.problem.layout.image(0).start] += image;
                f.params.theta[f.problem.layout.clip] += clip;
                f.rebuild();
                let initial = initial_radius(&f);
                let mask = ResidualMask::from_samples(&f.pass.residual_samples);
                let mut params = f.params.clone();
                let mut radius = Some(initial);
                let mut positive_radius = Some(initial);
                let mut evaluations = 0usize;
                let mut sample_evaluations = SampleEvaluations::default();
                let outcome = run_step_with(
                    &f,
                    &mut params,
                    &mask,
                    true,
                    &f.options,
                    &mut radius,
                    &mut positive_radius,
                    &mut evaluations,
                    &mut sample_evaluations,
                );
                if !matches!(outcome, FinalOutcome::Accepted(_)) {
                    continue;
                }
                let Some(trace) = last_attempt() else {
                    continue;
                };
                let (Some(analytic), Some(positive)) = (trace.analytic, trace.positive) else {
                    continue;
                };
                let analytic_ratio = realized_ratio(trace.cost, analytic.cost, analytic.prediction);
                let positive_ratio = realized_ratio(trace.cost, positive.cost, positive.prediction);
                if analytic_ratio == positive_ratio {
                    continue;
                }
                let analytic_expected =
                    RadiusMemory::default().adapt(initial, Some(analytic.evidence));
                let positive_expected =
                    RadiusMemory::default().adapt(initial, Some(positive.evidence));
                if analytic_expected == positive_expected {
                    continue;
                }
                found = Some((
                    trace,
                    radius,
                    positive_radius,
                    analytic_expected,
                    positive_expected,
                ));
                break 'search;
            }
        }
        let (trace, radius, positive_radius, analytic_expected, positive_expected) =
            found.expect("no fixture separates the two gains");
        let analytic = trace.analytic.expect("analytic candidate");
        let positive = trace.positive.expect("positive candidate");
        assert_eq!(
            Some(trace.applied),
            objective_pick(
                trace.cost,
                Some(RealizedCandidate {
                    step: analytic.step,
                    cost: analytic.cost,
                    feasible: analytic.feasible,
                }),
                Some(RealizedCandidate {
                    step: positive.step,
                    cost: positive.cost,
                    feasible: positive.feasible,
                }),
            ),
            "the applied step was not the objective pick"
        );
        let applied = match trace.applied {
            AppliedStep::Positive => positive,
            _ => analytic,
        };
        assert!(
            candidate_passes(
                trace.cost,
                applied.cost,
                applied.prediction,
                applied.feasible
            ),
            "the applied step did not pass its own ratio"
        );
        assert_eq!(
            radius,
            Some(analytic_expected),
            "the analytic radius did not use its own gain"
        );
        assert_eq!(
            positive_radius,
            Some(positive_expected),
            "the positive radius did not use its own gain"
        );
    }

    #[test]
    fn positive_work_limit_shrinks_only_the_positive_radius() {
        // A fixture whose first analytic candidate is accepted, so the radii after the step
        // follow from that one attempt.
        let mut found = None;
        'search: for seed in [0x51a8u64, 0x51a9, 0x51aa, 0x51ab, 0x51ac, 0x51ad] {
            for tone in [0.7, 0.4, 1.0, 0.2] {
                let mut f = fixture(2, 8, true, seed);
                f.params.theta[f.problem.layout.tone_c0] += tone;
                f.params.theta[f.problem.layout.image(0).start] += 0.4;
                f.params.theta[f.problem.layout.clip] += 0.02;
                f.rebuild();
                let initial = initial_radius(&f);
                let mask = ResidualMask::from_samples(&f.pass.residual_samples);
                let mut params = f.params.clone();
                let mut radius = Some(initial);
                let mut positive_radius = Some(initial);
                let mut evaluations = 0usize;
                let mut sample_evaluations = SampleEvaluations::default();
                set_positive_work_limit(Some(0));
                let outcome = run_step_with(
                    &f,
                    &mut params,
                    &mask,
                    true,
                    &f.options,
                    &mut radius,
                    &mut positive_radius,
                    &mut evaluations,
                    &mut sample_evaluations,
                );
                set_positive_work_limit(None);
                let distinguishing = last_attempt()
                    .and_then(|trace| trace.analytic.map(|analytic| (trace.cost, analytic)))
                    .is_some_and(|(cost, analytic)| {
                        realized_ratio(cost, analytic.cost, analytic.prediction) >= 0.25
                    });
                if matches!(outcome, FinalOutcome::Accepted(_))
                    && evaluations == 1
                    && distinguishing
                {
                    found = Some((initial, radius, positive_radius));
                    break 'search;
                }
            }
        }
        let (initial, radius, positive_radius) =
            found.expect("a fixture accepts its first analytic candidate");
        let trace = last_attempt().expect("an accepted attempt was recorded");
        assert!(trace.positive.is_none(), "the positive solve did not fail");
        let analytic = trace.analytic.expect("analytic candidate");
        let ratio = realized_ratio(trace.cost, analytic.cost, analytic.prediction);
        assert!(
            ratio >= 0.25,
            "the fixture's analytic gain does not distinguish a swapped gain"
        );
        assert_ne!(
            radius,
            initial.shrink(0.25),
            "the analytic radius matches the positive failure shrink"
        );
        assert_eq!(
            radius,
            Some(RadiusMemory::default().adapt(initial, Some(analytic.evidence))),
            "the analytic radius did not follow its own ratio"
        );
        assert_eq!(
            positive_radius,
            initial.shrink(0.25),
            "the failed positive solve did not shrink only its own radius"
        );
    }

    #[test]
    fn an_accepted_step_reaches_past_the_diagonal_ball_along_look_nuisance_cancellation() {
        let mut f = fixture(2, 8, true, 0x51a8);
        perturb(&mut f);
        let (globals, diagonal) = {
            let model = f.model();
            let mut scratch = FinalScratch::default();
            AnalyticModel::new(&model, &f.pass, &f.params, model.residual_data_scale)
                .expect("analytic model")
                .prepare(&mut scratch)
                .expect("analytic workspace");
            (model.globals.clone(), scratch.diagonal)
        };
        let radius = crate::TrustRadius::checked(1.0).expect("radius");
        let mask = ResidualMask::from_samples(&f.pass.residual_samples);
        let mut params = f.params.clone();
        let outcome = run_step_with(
            &f,
            &mut params,
            &mask,
            true,
            &f.options,
            &mut Some(radius),
            &mut Some(radius),
            &mut 0,
            &mut SampleEvaluations::default(),
        );
        assert!(matches!(outcome, FinalOutcome::Accepted(_)));
        let diagonal_norm = libm::sqrt(
            globals
                .iter()
                .zip(&diagonal)
                .map(|(global, weight)| {
                    let step = params.theta[*global] - f.params.theta[*global];
                    weight * step * step
                })
                .sum::<f64>(),
        );
        assert!(
            diagonal_norm > radius.get() * (1.0 + 1e-6),
            "diagonal norm {diagonal_norm:.6e} of a step inside radius {}",
            radius.get()
        );
    }

    #[test]
    fn budget_stops_before_a_second_pass() {
        let mut f = fixture(2, 8, true, 0x51a8);
        perturb(&mut f);
        let samples = f.problem.samples.len();
        let options = FitOptions {
            sweep_budget: samples as f64,
            ..f.options
        };
        let mask = ResidualMask::from_samples(&f.pass.residual_samples);
        let mut params = f.params.clone();
        let before = params.theta.clone();
        let mut radius = None;
        let mut positive_radius = None;
        let mut evaluations = 0usize;
        let mut sample_evaluations = SampleEvaluations::default();
        let outcome = run_step_with(
            &f,
            &mut params,
            &mask,
            true,
            &options,
            &mut radius,
            &mut positive_radius,
            &mut evaluations,
            &mut sample_evaluations,
        );
        assert!(matches!(outcome, FinalOutcome::Budget));
        assert_eq!(evaluations, 1);
        assert_eq!(sample_evaluations.get(), samples as u64);
        assert_eq!(params.theta, before, "a budget stop applied a candidate");
    }
}

/// Finite-difference oracles for [`AnalyticModel`] against the evaluated penalized objective.
#[cfg(all(test, feature = "synth"))]
mod analytic_oracle_tests {
    use super::*;

    const SEED: u64 = 0x5eed_0a71_c0de;
    const FD_STEP: f64 = 1e-6;
    const FD_LADDER: [f64; 10] = [
        1e-3,
        5e-4,
        2.5e-4,
        1.25e-4,
        6.25e-5,
        3.125e-5,
        1.5625e-5,
        7.8125e-6,
        3.90625e-6,
        1.953125e-6,
    ];

    struct Oracle {
        images: Vec<FitImage>,
        response_model: Option<ControlResponseModel>,
        problem: Problem,
        options: FitOptions,
        gradient_problem: Problem,
        gradient_options: FitOptions,
        params: Params,
        roles: Vec<Role>,
        lambdas: StageLambdas,
        blocks: Vec<BlockAcc>,
        penalties: Vec<Vec<f64>>,
        pass: PassOutput,
        data_scale: f64,
        mask: ResidualMask,
    }

    impl Oracle {
        fn model(&self) -> JointModel<'_> {
            JointModel::new(
                &self.problem.layout,
                &self.problem,
                &self.params,
                &self.options,
                &self.blocks,
                &self.penalties,
                &self.lambdas,
                &self.roles,
                &self.pass,
                self.data_scale,
                false,
                false,
                &self.mask,
            )
            .expect("joint model")
        }
    }

    fn build_response_model(data: &mut crate::synth::SyntheticDataset) -> ControlResponseModel {
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .expect("body schema validates");
        let sim = looklab_schema::SimKey::new("classic_chrome").expect("sim key");
        let mut model = ControlResponseModel::zeroed(&schema, 1, &sim, 1).expect("zeroed model");
        let index = model
            .controls
            .iter()
            .position(|control| !control.values.is_empty())
            .expect("a layer control with a non-default value");
        model.controls = vec![model.controls.swap_remove(index)];
        model.controls[0].values.truncate(1);
        model.controls[0].affects = vec![looklab_model::realization::Affect::Tone];
        model.wb.controls.clear();
        model.exposure.modes.clear();
        model.exposure.steps.clear();
        let key = model.controls[0].key.clone();
        let value = model.controls[0].values[0].value.clone();
        for image in &mut data.images {
            image.settings.set(key.clone(), value.clone());
        }
        model
    }

    fn oracle(
        images: usize,
        samples: usize,
        fit_residual: bool,
        response: bool,
        hessian_cap: Option<usize>,
        seed: u64,
    ) -> Oracle {
        let mut data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed,
            images,
            samples_per_image: samples,
            noise_ucs: 0.5,
            ..crate::synth::SynthConfig::default()
        });
        let response_model = response.then(|| build_response_model(&mut data));
        let options = FitOptions {
            seed,
            hessian_samples: hessian_cap.unwrap_or(usize::MAX),
            run_gcv: false,
            fit_residual,
            ..FitOptions::default()
        };
        let problem =
            Problem::new_with(&data.images, response_model.as_ref(), &options).expect("problem");
        if response {
            assert!(
                !problem.layout.response.is_empty(),
                "the response fixture has no response coordinates"
            );
        }
        let gradient_options = FitOptions {
            hessian_samples: 1,
            ..options
        };
        let gradient_problem =
            Problem::new_with(&data.images, response_model.as_ref(), &gradient_options)
                .expect("gradient problem");
        assert_eq!(
            gradient_problem.samples.len(),
            problem.samples.len(),
            "the gradient problem changed the sample set"
        );
        let layout = problem.layout.clone();
        let mut params = initial_params(&problem, &options);
        params.theta[layout.clip] = clip_coordinate(0.05);
        for index in 0..problem.images.len() {
            let range = layout.image(index);
            params.theta[range.start] += 0.05;
            params.theta[range.start + 1] += 0.02;
            params.theta[range.start + 2] -= 0.015;
        }
        for index in layout.modes.clone() {
            params.theta[index] += 0.05;
        }
        params.theta[layout.tint_a.start] += 0.002;
        params.theta[layout.g.start] += 0.002;
        params.theta[layout.r.start] -= 0.002;
        params.theta[layout.lambda.start] += 0.002;
        for (offset, value) in params.theta[layout.residual.clone()].iter_mut().enumerate() {
            *value = 0.01 * (((offset as i64 * 13) % 7) - 3) as f64;
        }
        let roles = prior_roles(&problem, &layout);
        let lambdas = StageLambdas {
            tone: 0.7,
            tint: 0.5,
            grl: 0.3,
            residual: 0.4,
            response_tone: RESPONSE_LAMBDA_FLOOR,
            response_tint: RESPONSE_LAMBDA_FLOOR,
            response_chroma: RESPONSE_LAMBDA_FLOOR,
            response_hue: RESPONSE_LAMBDA_FLOOR,
            response_lightness: RESPONSE_LAMBDA_FLOOR,
            response_wb: RESPONSE_LAMBDA_FLOOR,
        };
        let (_, mut blocks, penalties) = stage_blocks(&STAGES[4], &problem, &options);
        let rows = if hessian_cap.is_some() {
            crate::problem::HessianRows::Retained
        } else {
            crate::problem::HessianRows::All
        };
        let pass = problem.pass_with_retained_analytic_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
            rows,
        );
        assert!(
            !pass.infeasible && pass.cost.is_finite(),
            "oracle fixture is infeasible"
        );
        let data_scale = pass.active_samples.max(1) as f64 / pass.hessian_rows.max(1) as f64;
        if hessian_cap.is_some() {
            assert_eq!(pass.coupled_rows.len(), pass.hessian_rows);
        }
        let mask = ResidualMask::from_samples(&pass.residual_samples);
        Oracle {
            images: data.images,
            response_model,
            problem,
            options,
            gradient_problem,
            gradient_options,
            params,
            roles,
            lambdas,
            blocks,
            penalties,
            pass,
            data_scale,
            mask,
        }
    }

    fn prepared<'a, 'b>(
        model: &'a JointModel<'b>,
        pass: &'a PassOutput,
        params: &'a Params,
    ) -> (AnalyticModel<'a, 'b>, FinalScratch) {
        let full = AnalyticModel::new(model, pass, params, model.residual_data_scale)
            .expect("analytic model");
        let mut scratch = FinalScratch::default();
        full.prepare(&mut scratch).expect("analytic workspace");
        (full, scratch)
    }

    fn evaluated_gradient_checked(
        problem: &Problem,
        options: &FitOptions,
        roles: &[Role],
        lambdas: &StageLambdas,
        model: &JointModel<'_>,
        params: &Params,
    ) -> Option<Vec<f64>> {
        let (_, mut blocks, penalties) = stage_blocks(&STAGES[4], problem, options);
        let pass = problem.pass(
            params,
            STAGES[4].active,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
        );
        if pass.infeasible || !pass.cost.is_finite() {
            return None;
        }
        let layout = &problem.layout;
        let mut joint_of = vec![u32::MAX; layout.total];
        for (joint, &global) in model.globals.iter().enumerate() {
            joint_of[global] = joint as u32;
        }
        let mut gradient = vec![0.0_f64; model.dim];
        for (index, block) in blocks.iter().enumerate() {
            if block.kind == BlockKind::Residual {
                continue;
            }
            let lambda = block_lambda(block, lambdas);
            let values = block_gradients(
                layout,
                problem,
                params,
                options,
                block,
                &penalties[index],
                lambda,
                roles,
            );
            for (local, &global) in block.params.iter().enumerate() {
                let joint = joint_of[global];
                if joint != u32::MAX {
                    gradient[joint as usize] += values[local];
                }
            }
        }
        let ridge = 2.0 * lam(lambdas, BlockKind::Residual);
        let identity = identity_weight(BlockKind::Residual);
        let diagonal = residual_penalty_diagonal();
        let theta = &params.theta[layout.residual.clone()];
        for compact in 0..model.residual_count {
            let joint = model.residual_start + compact;
            let full = model.globals[joint] - layout.residual.start;
            gradient[joint] = ridge * laplacian_at(theta, full, &diagonal) + identity * theta[full]
                - pass.residual_gradient[full];
        }
        Some(gradient)
    }

    fn evaluated_gradient(
        problem: &Problem,
        options: &FitOptions,
        roles: &[Role],
        lambdas: &StageLambdas,
        model: &JointModel<'_>,
        params: &Params,
    ) -> Vec<f64> {
        evaluated_gradient_checked(problem, options, roles, lambdas, model, params)
            .expect("evaluated state is infeasible")
    }

    fn objective(
        problem: &Problem,
        options: &FitOptions,
        lambdas: &StageLambdas,
        params: &Params,
    ) -> f64 {
        let (_, mut blocks, penalties) = stage_blocks(&STAGES[4], problem, options);
        let pass = problem.pass(
            params,
            STAGES[4].active,
            &mut blocks,
            false,
            false,
            STAGES[4].neutral,
            IntentFilter::NativeOnly,
        );
        assert!(
            !pass.infeasible && pass.cost.is_finite(),
            "objective state is infeasible"
        );
        pass.cost + total_cost(problem, params, &blocks, &penalties, lambdas, options)
    }

    fn shifted(params: &Params, model: &JointModel<'_>, direction: &[f64], step: f64) -> Params {
        let mut trial = params.clone();
        for (joint, &global) in model.globals.iter().enumerate() {
            trial.theta[global] += step * direction[joint];
        }
        trial
    }

    fn central_difference(g_plus: &[f64], g_minus: &[f64], step: f64) -> Vec<f64> {
        g_plus
            .iter()
            .zip(g_minus)
            .map(|(plus, minus)| (plus - minus) / (2.0 * step))
            .collect()
    }

    struct LadderWindow {
        steps: [f64; 3],
        estimate: Vec<f64>,
        level: Vec<f64>,
    }

    /// Richardson estimates and level differences over consecutive `FD_LADDER` triples.
    fn gradient_finite_difference(
        oracle: &Oracle,
        problem: &Problem,
        options: &FitOptions,
        model: &JointModel<'_>,
        params: &Params,
        direction: &[f64],
    ) -> Vec<LadderWindow> {
        let differences: Vec<Vec<f64>> = FD_LADDER
            .iter()
            .map(|step| {
                let plus = shifted(params, model, direction, *step);
                let minus = shifted(params, model, direction, -*step);
                let g_plus = evaluated_gradient(
                    problem,
                    options,
                    &oracle.roles,
                    &oracle.lambdas,
                    model,
                    &plus,
                );
                let g_minus = evaluated_gradient(
                    problem,
                    options,
                    &oracle.roles,
                    &oracle.lambdas,
                    model,
                    &minus,
                );
                central_difference(&g_plus, &g_minus, *step)
            })
            .collect();
        differences
            .windows(3)
            .enumerate()
            .map(|(offset, window)| {
                let mut estimate = Vec::with_capacity(window[0].len());
                let mut level = Vec::with_capacity(window[0].len());
                for index in 0..window[0].len() {
                    let coarse = window[0][index];
                    let fine = window[1][index];
                    let finest = window[2][index];
                    let first = (4.0 * fine - coarse) / 3.0;
                    let second = (4.0 * finest - fine) / 3.0;
                    let third = (16.0 * second - first) / 15.0;
                    estimate.push(third);
                    level.push((second - third).abs());
                }
                LadderWindow {
                    steps: [
                        FD_LADDER[offset],
                        FD_LADDER[offset + 1],
                        FD_LADDER[offset + 2],
                    ],
                    estimate,
                    level,
                }
            })
            .collect()
    }

    fn assert_ladder(
        label: &str,
        windows: &[LadderWindow],
        joint: usize,
        global: usize,
        expected: f64,
    ) {
        let tolerance = 1e-6 * (1.0 + expected.abs());
        let mut worst_normalized = (0.0_f64, 0.0_f64, 0.0_f64, [0.0_f64; 3]);
        let mut worst_absolute = (0.0_f64, 0.0_f64, 0.0_f64, [0.0_f64; 3]);
        let mut diagnostics = Vec::new();
        for window in windows {
            let estimate = window.estimate[joint];
            let level = window.level[joint];
            let error = (estimate - expected).abs();
            if level <= tolerance && error <= tolerance {
                return;
            }
            let normalized = error / tolerance;
            if normalized > worst_normalized.0 {
                worst_normalized = (normalized, level, error, window.steps);
            }
            if error > worst_absolute.0 {
                worst_absolute = (error, level, estimate, window.steps);
            }
            diagnostics.push(format!(
                "steps {:?} level {level:.3e} estimate {estimate:.9e} error {error:.3e}",
                window.steps
            ));
        }
        panic!(
            "{label} joint {joint} global {global}: no window both resolved and accurate; tolerance {tolerance:.3e}; worst normalized {:.3e} level {:.3e} error {:.3e} steps {:?}; worst absolute {:.3e} level {:.3e} estimate {:.9e} steps {:?}; {diagnostics:?}",
            worst_normalized.0,
            worst_normalized.1,
            worst_normalized.2,
            worst_normalized.3,
            worst_absolute.0,
            worst_absolute.1,
            worst_absolute.2,
            worst_absolute.3,
        );
    }

    fn reweighted_problem(oracle: &Oracle) -> (Problem, FitOptions) {
        let options = FitOptions {
            hessian_samples: 1,
            ..oracle.options
        };
        let mut problem =
            Problem::new_with(&oracle.images, oracle.response_model.as_ref(), &options)
                .expect("reweighted problem");
        assert_eq!(
            problem.samples.len(),
            oracle.problem.samples.len(),
            "the reweighted problem changed the sample set"
        );
        let mut selected = vec![false; problem.samples.len()];
        for &index in &oracle.problem.hessian {
            selected[index as usize] = true;
        }
        for (index, sample) in problem.samples.iter_mut().enumerate() {
            sample.weight = if selected[index] {
                sample.weight * oracle.data_scale
            } else {
                0.0
            };
        }
        (problem, options)
    }

    fn direction_masks(oracle: &Oracle, model: &JointModel<'_>) -> Vec<(&'static str, Vec<f64>)> {
        let layout = &oracle.problem.layout;
        let image_count = oracle.problem.images.len();
        let mixed: Vec<f64> = (0..model.dim)
            .map(|joint| {
                let value = ((model.globals[joint] as u64 * 37 + 11) % 19) as f64 - 9.0;
                if value == 0.0 { 1.0 } else { value }
            })
            .collect();
        let mask = |keep: &dyn Fn(usize) -> bool| -> Vec<f64> {
            mixed
                .iter()
                .enumerate()
                .map(|(joint, value)| {
                    if keep(model.globals[joint]) {
                        *value
                    } else {
                        0.0
                    }
                })
                .collect()
        };
        let is_image =
            |global: usize| (0..image_count).any(|index| layout.image(index).contains(&global));
        let mut directions = vec![("mixed", mixed.clone())];
        directions.push(("clip", mask(&|global| global == layout.clip)));
        directions.push((
            "residual",
            mask(&|global| layout.residual.contains(&global)),
        ));
        directions.push(("image", mask(&|global| is_image(global))));
        directions.push((
            "native",
            mask(&|global| {
                !layout.response.contains(&global)
                    && !layout.residual.contains(&global)
                    && global != layout.clip
                    && !is_image(global)
            }),
        ));
        if !layout.response.is_empty() {
            directions.push((
                "response",
                mask(&|global| layout.response.contains(&global)),
            ));
        }
        directions
    }

    fn richardson_check(
        oracle: &Oracle,
        problem: &Problem,
        options: &FitOptions,
        model: &JointModel<'_>,
        full: &AnalyticModel<'_, '_>,
        scratch: &mut FinalScratch,
    ) {
        const WINDOWS: [[f64; 3]; 3] = [
            [1e-5, 5e-6, 2.5e-6],
            [1e-4, 5e-5, 2.5e-5],
            [1e-3, 5e-4, 2.5e-4],
        ];
        const MAX_REPORTED: usize = 8;
        let base = evaluated_gradient(
            problem,
            options,
            &oracle.roles,
            &oracle.lambdas,
            model,
            &oracle.params,
        );
        let mut failures = Vec::new();
        let mut failure_count = 0usize;
        for (label, direction) in direction_masks(oracle, model) {
            assert!(
                direction.iter().any(|value| *value != 0.0),
                "{label} direction is zero"
            );
            let direction_scale = direction
                .iter()
                .fold(0.0_f64, |scale, value| scale.max(value.abs()));
            let mut windows = Vec::with_capacity(WINDOWS.len());
            for steps in &WINDOWS {
                let mut differences = Vec::with_capacity(steps.len());
                let mut feasible = true;
                for step in steps {
                    let plus = shifted(&oracle.params, model, &direction, *step);
                    let minus = shifted(&oracle.params, model, &direction, -*step);
                    let Some(g_plus) = evaluated_gradient_checked(
                        problem,
                        options,
                        &oracle.roles,
                        &oracle.lambdas,
                        model,
                        &plus,
                    ) else {
                        feasible = false;
                        break;
                    };
                    let Some(g_minus) = evaluated_gradient_checked(
                        problem,
                        options,
                        &oracle.roles,
                        &oracle.lambdas,
                        model,
                        &minus,
                    ) else {
                        feasible = false;
                        break;
                    };
                    differences.push(central_difference(&g_plus, &g_minus, *step));
                }
                windows.push((*steps, feasible.then_some(differences)));
            }
            let mut product = vec![0.0_f64; model.dim];
            full.apply(&direction, &mut product, &mut scratch.hessian)
                .expect("analytic product");
            for joint in 0..model.dim {
                let expected = product[joint];
                let tolerance = 1e-6 * (1.0 + expected.abs());
                let mut matched = false;
                for (_, differences) in &windows {
                    let Some(differences) = differences else {
                        continue;
                    };
                    let first = (4.0 * differences[1][joint] - differences[0][joint]) / 3.0;
                    let second = (4.0 * differences[2][joint] - differences[1][joint]) / 3.0;
                    let third = (16.0 * second - first) / 15.0;
                    if (second - third).abs() <= tolerance && (third - expected).abs() <= tolerance
                    {
                        matched = true;
                        break;
                    }
                }
                if matched {
                    continue;
                }
                failure_count += 1;
                if failures.len() >= MAX_REPORTED {
                    continue;
                }
                let mut message = format!(
                    "{label} joint {joint} global {}: analytic {expected:.9e} tolerance {tolerance:.3e}; base gradient {:.9e}; direction scale {direction_scale:.3e}",
                    model.globals[joint], base[joint]
                );
                for (index, (steps, differences)) in windows.iter().enumerate() {
                    let Some(differences) = differences else {
                        message.push_str(&format!("; window {index} steps {steps:?} infeasible"));
                        continue;
                    };
                    let first = (4.0 * differences[1][joint] - differences[0][joint]) / 3.0;
                    let second = (4.0 * differences[2][joint] - differences[1][joint]) / 3.0;
                    let third = (16.0 * second - first) / 15.0;
                    let level = (second - third).abs();
                    let error = (third - expected).abs();
                    message.push_str(&format!(
                        "; window {index} steps {steps:?} level {level:.3e} estimate {third:.9e} error {error:.3e} converged {} matches {}",
                        level <= tolerance,
                        error <= tolerance
                    ));
                }
                failures.push(message);
            }
        }
        assert!(
            failure_count == 0,
            "analytic Hessian finite-difference diagnostics ({failure_count} components):\n{}",
            failures.join("\n")
        );
    }

    fn assert_required_terms(oracle: &Oracle, model: &JointModel<'_>) {
        let layout = &oracle.problem.layout;
        assert!(
            model.globals.contains(&layout.clip),
            "clip coordinate is not free"
        );
        assert!(model.residual_count > 0, "no free residual coordinates");
        assert!(
            model
                .globals
                .iter()
                .any(|global| layout.residual.contains(global)),
            "residual coordinates are not in the joint model"
        );
        assert!(
            model.globals.contains(&layout.tone_c0),
            "tone coordinate is not free"
        );
        assert!(
            model
                .globals
                .iter()
                .any(|global| layout.tint_a.contains(global)),
            "tint coordinate is not free"
        );
        assert!(
            model.globals.iter().any(|global| layout.g.contains(global)),
            "G coordinate is not free"
        );
        assert!(
            model.globals.iter().any(|global| layout.r.contains(global)),
            "R coordinate is not free"
        );
        assert!(
            model
                .globals
                .iter()
                .any(|global| layout.lambda.contains(global)),
            "lambda coordinate is not free"
        );
        assert!(
            (0..oracle.problem.images.len())
                .any(|index| model.globals.contains(&layout.image(index).start)),
            "image exposure coordinate is not free"
        );
        assert!(
            (0..oracle.problem.images.len())
                .any(|index| model.globals.contains(&(layout.image(index).start + 1))),
            "image WB coordinate is not free"
        );
        if !layout.response.is_empty() {
            assert!(
                model
                    .globals
                    .iter()
                    .any(|global| layout.response.contains(global)),
                "response coordinates are not in the joint model"
            );
        }
        assert!(
            model.rows.iter().any(|row| row.robust.abs() > 1e-12),
            "no Student-t radial curvature in the retained rows"
        );
        assert!(
            model.rows.iter().any(|row| {
                row.penalty
                    .as_ref()
                    .and_then(|penalty| penalty.gn())
                    .is_some_and(|gn| gn.iter().any(|value| value.abs() > 1e-12))
            }),
            "no domain penalty curvature in the retained rows"
        );
        assert!(
            model
                .rows
                .iter()
                .any(|row| !row.residual_columns.is_empty()),
            "no residual cross columns in the retained rows"
        );
        assert!(
            oracle.params.theta[layout.residual.clone()]
                .iter()
                .any(|value| value.abs() > 1e-6),
            "the fixture residual state is zero"
        );
    }

    fn assert_close(
        actual: f64,
        expected: f64,
        tolerance: f64,
        label: &str,
        joint: usize,
        global: usize,
    ) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{label} joint {joint} global {global}: {actual:.9e} vs {expected:.9e} (tolerance {tolerance:.3e})"
        );
    }

    #[test]
    fn bounded_ordinary_cache_preserves_exact_positive_and_schur_products() {
        use crate::problem::CurvatureMode;
        fn bits(values: &[f64]) -> Vec<u64> {
            values.iter().map(|value| value.to_bits()).collect()
        }
        for (samples, cap, response) in [(4, None, false), (8, Some(7), true)] {
            for mode in [CurvatureMode::GaussNewton, CurvatureMode::Analytic] {
                for budget in [0, 96 * 1024, 8 * 1024 * 1024] {
                    let oracle = oracle(2, samples, true, response, cap, SEED ^ 0x71);
                    oracle.problem.set_cache_budget_for_test(budget);
                    let rows = if cap.is_some() {
                        HessianRows::Retained
                    } else {
                        HessianRows::All
                    };
                    let (_, mut reference_blocks, _) =
                        stage_blocks(&STAGES[4], &oracle.problem, &oracle.options);
                    let reference_pass = match mode {
                        CurvatureMode::Analytic => oracle.problem.pass_with_retained_analytic_rows(
                            &oracle.params,
                            ActiveColumns::ALL,
                            &mut reference_blocks,
                            false,
                            false,
                            STAGES[4].neutral,
                            IntentFilter::NativeOnly,
                            rows,
                        ),
                        CurvatureMode::GaussNewton => oracle.problem.pass_with_retained_rows(
                            &oracle.params,
                            ActiveColumns::ALL,
                            &mut reference_blocks,
                            false,
                            false,
                            STAGES[4].neutral,
                            IntentFilter::NativeOnly,
                            true,
                            matches!(rows, HessianRows::All),
                        ),
                    };
                    let reference = JointModel::new(
                        &oracle.problem.layout,
                        &oracle.problem,
                        &oracle.params,
                        &oracle.options,
                        &reference_blocks,
                        &oracle.penalties,
                        &oracle.lambdas,
                        &oracle.roles,
                        &reference_pass,
                        oracle.data_scale,
                        false,
                        false,
                        &oracle.mask,
                    )
                    .expect("retained model");
                    let (_, mut blocks, _) =
                        stage_blocks(&STAGES[4], &oracle.problem, &oracle.options);
                    let mut live_params = oracle.params.clone();
                    let pass = streamed_pass(
                        &oracle.problem,
                        &live_params,
                        ActiveColumns::ALL,
                        &mut blocks,
                        false,
                        false,
                        STAGES[4].neutral,
                        IntentFilter::NativeOnly,
                        rows,
                        mode,
                    );
                    assert!(!pass.infeasible && pass.cost.is_finite());
                    assert_eq!(pass.cost.to_bits(), reference_pass.cost.to_bits());
                    assert_eq!(pass.hessian_rows, reference_pass.hessian_rows);
                    assert_eq!(pass.active_samples, reference_pass.active_samples);
                    let streamed_mask = ResidualMask::from_pass(&pass);
                    assert_eq!(streamed_mask.free(), oracle.mask.free());
                    let model = JointModel::new(
                        &oracle.problem.layout,
                        &oracle.problem,
                        &live_params,
                        &oracle.options,
                        &blocks,
                        &oracle.penalties,
                        &oracle.lambdas,
                        &oracle.roles,
                        &pass,
                        oracle.data_scale,
                        false,
                        false,
                        &streamed_mask,
                    )
                    .expect("streamed model");
                    assert!(model.residual_count > 0 && model.border_count > 0);
                    assert_eq!(model.globals, reference.globals);
                    assert_eq!(bits(&model.rhs), bits(&reference.rhs));
                    let source = pass.source.as_ref().expect("source");
                    let before = source.stats();
                    assert!(before.cache_bytes <= budget);
                    if budget == 0 {
                        assert_eq!(before.cached_rows, 0);
                    } else if budget == 8 * 1024 * 1024 {
                        assert_eq!(before.cached_rows, before.rows);
                    }
                    let direction: Vec<f64> = (0..model.dim)
                        .map(|index| ((index % 13) as f64 - 6.0) * 0.002)
                        .collect();
                    let mut actual = vec![0.0; model.dim];
                    let mut expected = vec![0.0; model.dim];
                    model.apply_positive(&direction, &mut actual);
                    reference.apply_positive(&direction, &mut expected);
                    assert!(actual.iter().all(|value| value.is_finite()));
                    assert_eq!(bits(&actual), bits(&expected));
                    if mode == CurvatureMode::Analytic {
                        let full =
                            AnalyticModel::new(&model, &pass, &live_params, oracle.data_scale)
                                .expect("streamed analytic model");
                        let (reference_full, mut reference_scratch) =
                            prepared(&reference, &reference_pass, &oracle.params);
                        let mut scratch = FinalScratch::default();
                        full.prepare(&mut scratch).expect("streamed scratch");
                        full.apply(&direction, &mut actual, &mut scratch.hessian)
                            .expect("streamed exact product");
                        reference_full
                            .apply(&direction, &mut expected, &mut reference_scratch.hessian)
                            .expect("retained exact product");
                        assert!(actual.iter().all(|value| value.is_finite()));
                        assert_eq!(bits(&actual), bits(&expected));
                        for value in &mut live_params.theta {
                            *value += 0.01;
                        }
                        full.apply(&direction, &mut actual, &mut scratch.hessian)
                            .expect("frozen exact product");
                        assert_eq!(bits(&actual), bits(&expected));
                    }
                    let solve = JointSolve::new(&model, 0.1).expect("streamed Schur blocks");
                    let reference_solve =
                        JointSolve::new(&reference, 0.1).expect("retained Schur blocks");
                    let reduced = model.outer_count + model.residual_count;
                    let mut reduced_actual = vec![0.0; reduced];
                    let mut reduced_expected = vec![0.0; reduced];
                    let mut eliminated = vec![0.0; model.dim];
                    let mut reference_eliminated = vec![0.0; model.dim];
                    let mut buffer = scratch_buffer(&model);
                    let mut reference_buffer = scratch_buffer(&reference);
                    solve.apply_reduced(
                        &model,
                        &direction[..reduced],
                        &mut reduced_actual,
                        &mut eliminated,
                        &mut split_scratch(&mut buffer, &model),
                    );
                    reference_solve.apply_reduced(
                        &reference,
                        &direction[..reduced],
                        &mut reduced_expected,
                        &mut reference_eliminated,
                        &mut split_scratch(&mut reference_buffer, &reference),
                    );
                    assert!(reduced_actual.iter().all(|value| value.is_finite()));
                    assert_eq!(bits(&reduced_actual), bits(&reduced_expected));
                    let after = source.stats();
                    assert_eq!(after.failed_visits, 0);
                    if before.cached_rows == before.rows {
                        assert_eq!(
                            after.regenerated_linear_rows,
                            before.regenerated_linear_rows
                        );
                        assert_eq!(
                            after.regenerated_curvature_rows,
                            before.regenerated_curvature_rows
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn analytic_gradient_matches_the_evaluated_penalized_gradient() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ response as u64);
            let model = oracle.model();
            let (_, scratch) = prepared(&model, &oracle.pass, &oracle.params);
            assert_required_terms(&oracle, &model);
            let gradient = evaluated_gradient(
                &oracle.gradient_problem,
                &oracle.gradient_options,
                &oracle.roles,
                &oracle.lambdas,
                &model,
                &oracle.params,
            );
            for joint in 0..model.dim {
                let expected = -model.rhs[joint];
                let tolerance = 1e-9 * expected.abs().max(1.0);
                assert_close(
                    gradient[joint],
                    expected,
                    tolerance,
                    &format!("response {response} evaluated gradient"),
                    joint,
                    model.globals[joint],
                );
                assert_close(
                    scratch.gradient[joint],
                    expected,
                    tolerance,
                    &format!("response {response} prepared gradient"),
                    joint,
                    model.globals[joint],
                );
            }
        }
    }

    #[test]
    fn finite_difference_of_the_evaluated_gradient_matches_the_analytic_hessian() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ 0x101 ^ response as u64);
            let model = oracle.model();
            let (full, mut scratch) = prepared(&model, &oracle.pass, &oracle.params);
            assert_required_terms(&oracle, &model);
            let base = evaluated_gradient(
                &oracle.gradient_problem,
                &oracle.gradient_options,
                &oracle.roles,
                &oracle.lambdas,
                &model,
                &oracle.params,
            );
            for (label, direction) in direction_masks(&oracle, &model) {
                assert!(
                    direction.iter().any(|value| *value != 0.0),
                    "response {response} {label} direction is zero"
                );
                let plus = shifted(&oracle.params, &model, &direction, FD_STEP);
                let minus = shifted(&oracle.params, &model, &direction, -FD_STEP);
                let estimate = gradient_finite_difference(
                    &oracle,
                    &oracle.gradient_problem,
                    &oracle.gradient_options,
                    &model,
                    &oracle.params,
                    &direction,
                );
                let mut product = vec![0.0_f64; model.dim];
                full.apply(&direction, &mut product, &mut scratch.hessian)
                    .expect("analytic product");
                for joint in 0..model.dim {
                    assert_ladder(
                        &format!("response {response} {label} gradient finite difference"),
                        &estimate,
                        joint,
                        model.globals[joint],
                        product[joint],
                    );
                }
                let f_plus = objective(
                    &oracle.gradient_problem,
                    &oracle.gradient_options,
                    &oracle.lambdas,
                    &plus,
                );
                let f_minus = objective(
                    &oracle.gradient_problem,
                    &oracle.gradient_options,
                    &oracle.lambdas,
                    &minus,
                );
                let slope = (f_plus - f_minus) / (2.0 * FD_STEP);
                let directional = crate::solve::dot(&base, &direction);
                let tolerance = 1e-5 * (1.0 + slope.abs().max(directional.abs()));
                assert!(
                    (slope - directional).abs() <= tolerance,
                    "response {response} {label}: objective finite difference {slope:.9e} vs gradient {directional:.9e} (tolerance {tolerance:.3e})"
                );
            }
        }
    }

    #[test]
    fn joint_tone_model_matches_the_objective_along_an_active_response_face() {
        let oracle = oracle(2, 10, false, true, None, SEED ^ 0x5);
        let layout = &oracle.problem.layout;
        let increments = ToneIncrements::new(&oracle.problem);
        let (delta, beta) = increments
            .pairs()
            .find(|(_, beta)| oracle.params.theta[*beta] > 0.1)
            .expect("interior base increment");
        let mut params = oracle.params.clone();
        params.theta[delta] = -params.theta[beta];
        let (_, mut blocks, penalties) = stage_blocks(&STAGES[4], &oracle.problem, &oracle.options);
        let pass = oracle.problem.pass_with_analytic_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            HessianRows::All,
        );
        let model = JointModel::new_with_payload(
            layout,
            &oracle.problem,
            &params,
            &oracle.options,
            &blocks,
            &penalties,
            &oracle.lambdas,
            &oracle.roles,
            &pass,
            1.0,
            false,
            false,
            &oracle.mask,
            ToneBasis::Realized,
            ordinary_rows::CachePayload::Analytic,
        )
        .expect("joint model on the boundary");
        let (full, mut scratch) = prepared(&model, &pass, &params);
        let coordinate = model
            .globals
            .iter()
            .position(|global| *global == beta)
            .expect("the base increment can move along the response boundary");
        let mut direction = vec![0.0; model.dim];
        direction[coordinate] = 1.0;
        let cost_along = |step| {
            let mut trial = params.clone();
            model.tone_increments.land(
                layout,
                &model.globals,
                &params.theta,
                &mut trial.theta,
                direction.iter().map(|value| step * value),
            );
            assert_eq!(trial.theta[delta], -trial.theta[beta]);
            objective(&oracle.problem, &oracle.options, &oracle.lambdas, &trial)
        };
        let h = 1e-3;
        let (minus, base, plus) = (cost_along(-h), cost_along(0.0), cost_along(h));
        let slope = (plus - minus) / (2.0 * h);
        let curvature = ((plus - base) + (minus - base)) / (h * h);
        let mut product = vec![0.0; model.dim];
        full.apply(&direction, &mut product, &mut scratch.hessian)
            .expect("analytic product");
        let expected_slope = -model.rhs[coordinate];
        let expected_curvature = product[coordinate];
        assert!(
            (slope - expected_slope).abs() <= 1e-5 * (1.0 + slope.abs()),
            "objective slope {slope:e}, model {expected_slope:e}"
        );
        assert!(
            (curvature - expected_curvature).abs() <= 1e-4 * (1.0 + curvature.abs()),
            "objective curvature {curvature:e}, model {expected_curvature:e}"
        );
    }

    #[test]
    fn hessian_finite_difference_richardson_converges_to_the_analytic_operator() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ 0x101 ^ response as u64);
            let model = oracle.model();
            let (full, mut scratch) = prepared(&model, &oracle.pass, &oracle.params);
            assert_required_terms(&oracle, &model);
            richardson_check(
                &oracle,
                &oracle.gradient_problem,
                &oracle.gradient_options,
                &model,
                &full,
                &mut scratch,
            );
        }
        let oracle = oracle(2, 8, true, false, Some(9), SEED ^ 0x404);
        let model = oracle.model();
        let (full, mut scratch) = prepared(&model, &oracle.pass, &oracle.params);
        assert_required_terms(&oracle, &model);
        let (reweighted, reweighted_options) = reweighted_problem(&oracle);
        richardson_check(
            &oracle,
            &reweighted,
            &reweighted_options,
            &model,
            &full,
            &mut scratch,
        );
    }

    #[test]
    fn analytic_hessian_is_symmetric_on_free_native_response_and_residual_coordinates() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ 0x202 ^ response as u64);
            let model = oracle.model();
            let (full, mut scratch) = prepared(&model, &oracle.pass, &oracle.params);
            let probes: Vec<Vec<f64>> = (0..4u64)
                .map(|seed| {
                    (0..model.dim)
                        .map(|joint| {
                            let value =
                                ((model.globals[joint] as u64 * (17 + 2 * seed) + 31 * seed + 7)
                                    % 23) as f64
                                    - 11.0;
                            if value == 0.0 { 0.5 } else { value }
                        })
                        .collect()
                })
                .collect();
            let mut products = Vec::with_capacity(probes.len());
            for probe in &probes {
                let mut product = vec![0.0_f64; model.dim];
                full.apply(probe, &mut product, &mut scratch.hessian)
                    .expect("analytic product");
                products.push(product);
            }
            for left in 0..probes.len() {
                for right in left..probes.len() {
                    let forward = crate::solve::dot(&probes[left], &products[right]);
                    let reverse = crate::solve::dot(&probes[right], &products[left]);
                    let tolerance = 1e-7 * forward.abs().max(reverse.abs()).max(1.0);
                    assert!(
                        (forward - reverse).abs() <= tolerance,
                        "response {response} Hessian asymmetry on probes {left}/{right}: {forward:.9e} vs {reverse:.9e}"
                    );
                }
            }
        }
    }

    #[test]
    fn preconditioner_is_symmetric_and_positive_on_free_coordinates() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ 0x303 ^ response as u64);
            let model = oracle.model();
            let solve = JointSolve::new(&model, 0.0).expect("preconditioner factorization");
            let mut coupled = CoupledScratch::new(&model);
            let mut precondition = |probe: &[f64]| -> Vec<f64> {
                let mut out = vec![0.0_f64; model.dim];
                solve
                    .precondition_coupled(&model, probe, &mut out, &mut coupled)
                    .expect("preconditioner");
                out
            };
            let layout = &oracle.problem.layout;
            let mut targets = vec![layout.clip];
            if model.residual_count > 0 {
                targets.push(model.globals[model.residual_start]);
            }
            targets.push(layout.tone_c0);
            targets.push(layout.tint_a.start);
            targets.push(layout.g.start);
            targets.push(layout.r.start);
            targets.push(layout.lambda.start);
            targets.push(layout.image(0).start);
            targets.push(layout.image(0).start + 1);
            targets.push(layout.image(0).start + 2);
            if !layout.response.is_empty() {
                targets.push(layout.response.start);
            }
            for target in targets {
                let Some(joint) = model.globals.iter().position(|global| *global == target) else {
                    continue;
                };
                let mut probe = vec![0.0_f64; model.dim];
                probe[joint] = 1.0;
                let applied = precondition(&probe);
                let energy = crate::solve::dot(&probe, &applied);
                assert!(
                    energy.is_finite() && energy > 0.0,
                    "response {response} preconditioner is not positive at global {target}: {energy:.9e}"
                );
            }
            let probes: Vec<Vec<f64>> = (0..4u64)
                .map(|seed| {
                    (0..model.dim)
                        .map(|joint| {
                            let value =
                                ((joint as u64 * (7 + 2 * seed) + 5 * seed + 3) % 11) as f64 - 5.0;
                            if value == 0.0 { 0.5 } else { value }
                        })
                        .collect()
                })
                .collect();
            let mut images = Vec::with_capacity(probes.len());
            for probe in &probes {
                let applied = precondition(probe);
                let energy = crate::solve::dot(probe, &applied);
                assert!(
                    energy.is_finite() && energy > 0.0,
                    "response {response} preconditioner is not positive on a dense probe: {energy:.9e}"
                );
                images.push(applied);
            }
            for left in 0..probes.len() {
                for right in left..probes.len() {
                    let forward = crate::solve::dot(&probes[left], &images[right]);
                    let reverse = crate::solve::dot(&probes[right], &images[left]);
                    let tolerance = 1e-9 * forward.abs().max(reverse.abs()).max(1.0);
                    assert!(
                        (forward - reverse).abs() <= tolerance,
                        "response {response} preconditioner is asymmetric on probes {left}/{right}: {forward:.9e} vs {reverse:.9e}"
                    );
                }
            }
        }
    }

    #[test]
    fn joint_preconditioner_groups_use_the_gauss_newton_metric() {
        for response in [false, true] {
            let oracle = oracle(2, 8, true, response, None, SEED ^ 0x505 ^ response as u64);
            let model = oracle.model();
            let choices = JointSolve::group_choices(&model).expect("preconditioner factorization");
            assert!(
                !choices.is_empty(),
                "the joint model has no preconditioner groups"
            );
            for choice in &choices {
                assert_eq!(
                    choice.choice,
                    PreconditionerChoice::Reduced,
                    "response {response}: group {}+{} fell back to {}",
                    choice.start,
                    choice.width,
                    choice.choice.label()
                );
            }
        }
    }

    #[test]
    fn nonunit_data_scale_matches_a_reweighted_full_objective_gradient_fd() {
        let oracle = oracle(2, 8, true, false, Some(9), SEED ^ 0x404);
        assert!(
            oracle.data_scale > 1.0 + 1e-9,
            "the fixture data scale is unit: {}",
            oracle.data_scale
        );
        let model = oracle.model();
        let (full, mut scratch) = prepared(&model, &oracle.pass, &oracle.params);
        assert_required_terms(&oracle, &model);
        let (reweighted, reweighted_options) = reweighted_problem(&oracle);
        let base = evaluated_gradient(
            &reweighted,
            &reweighted_options,
            &oracle.roles,
            &oracle.lambdas,
            &model,
            &oracle.params,
        );
        for (label, direction) in direction_masks(&oracle, &model) {
            assert!(
                direction.iter().any(|value| *value != 0.0),
                "{label} direction is zero"
            );
            let plus = shifted(&oracle.params, &model, &direction, FD_STEP);
            let minus = shifted(&oracle.params, &model, &direction, -FD_STEP);
            let estimate = gradient_finite_difference(
                &oracle,
                &reweighted,
                &reweighted_options,
                &model,
                &oracle.params,
                &direction,
            );
            let mut product = vec![0.0_f64; model.dim];
            full.apply(&direction, &mut product, &mut scratch.hessian)
                .expect("analytic product");
            for joint in 0..model.dim {
                assert_ladder(
                    &format!("nonunit scale {label} gradient finite difference"),
                    &estimate,
                    joint,
                    model.globals[joint],
                    product[joint],
                );
            }
            let f_plus = objective(&reweighted, &reweighted_options, &oracle.lambdas, &plus);
            let f_minus = objective(&reweighted, &reweighted_options, &oracle.lambdas, &minus);
            let slope = (f_plus - f_minus) / (2.0 * FD_STEP);
            let directional = crate::solve::dot(&base, &direction);
            let tolerance = 1e-5 * (1.0 + slope.abs().max(directional.abs()));
            assert!(
                (slope - directional).abs() <= tolerance,
                "nonunit scale {label}: objective finite difference {slope:.9e} vs gradient {directional:.9e} (tolerance {tolerance:.3e})"
            );
        }
    }
}

#[cfg(all(test, feature = "synth"))]
mod fallback_tests {
    use super::*;

    fn group_model(
        matrix: [f64; 4],
        fixed: [f64; 2],
        data_diagonal: [f64; 2],
        image_outer: [f64; 2],
        image_data: f64,
    ) -> JointModel<'static> {
        JointModel {
            images: vec![vec![2]],
            globals: vec![0, 1, 2],
            rows: Vec::new(),
            row_source: None,
            tone_increments: ToneIncrements::default(),
            exposure_gauge: ExposureGauge::default(),
            exposure_feasible: true,
            rhs: vec![1.0, 1.0, 0.0],
            fixed: vec![fixed[0], fixed[1], 0.0],
            floor: vec![0.0; 3],
            penalty: Vec::new(),
            penalty_diagonal: vec![0.0; 3],
            data_diagonal: vec![data_diagonal[0], data_diagonal[1], 1.0],
            image_outer: vec![image_outer.to_vec()],
            image_border: vec![Vec::new()],
            image_data: vec![vec![image_data]],
            outer_border: Vec::new(),
            border_data: Vec::new(),
            image_range: vec![(2, 1)],
            joint_image: Rc::new(vec![u32::MAX, u32::MAX, 0]),
            joint_local: vec![0, 0, 0],
            groups: vec![JointGroup {
                start: 0,
                matrix: matrix.to_vec(),
            }],
            outer_count: 2,
            border_count: 0,
            residual_start: 3,
            residual_count: 0,
            residual_local_of: Vec::new(),
            residual_data_scale: 1.0,
            residuals: ResidualSamples::Slice(&[]),
            image_width: 1,
            dim: 3,
            robust: false,
            second: false,
        }
    }

    fn apply(solve: &JointSolve, residual: [f64; 2]) -> [f64; 2] {
        let mut z = [0.0_f64; 2];
        solve.precondition(&residual, &mut z);
        z
    }

    #[test]
    fn diagonal_fallback_keeps_the_computed_cross_response_terms() {
        let model = group_model(
            [-10.0, 17.0, 17.0, -10.0],
            [10.0, 10.0],
            [10.0, 10.0],
            [1.0, 2.0],
            1.0,
        );
        let (solve, groups) = JointSolve::diagnostic(&model, 1.0).expect("diagonal");
        assert_eq!(groups[0].choice, PreconditionerChoice::Diagonal);

        let x = apply(&solve, [1.0, 0.0]);
        let y = apply(&solve, [0.0, 1.0]);

        // The retained fallback corrections are (1/2)² and (2/2)².
        let determinant = 19.75 * 19.0 - 17.0 * 17.0;
        assert!((x[0] - 19.0 / determinant).abs() <= 1e-12);
        assert!((x[1] + 17.0 / determinant).abs() <= 1e-12);
        assert!((y[0] + 17.0 / determinant).abs() <= 1e-12);
        assert!((y[1] - 19.75 / determinant).abs() <= 1e-12);
    }
}

/// A stage boundary must not adopt a step that no pass has evaluated.
#[cfg(all(test, feature = "synth"))]
mod look_only_domain_tests {
    use super::*;

    const CLIP_K: f64 = 0.03;
    const SEED: u64 = 0x5eed_0b1e;

    fn frozen() -> ActiveColumns {
        ActiveColumns {
            image: false,
            mode: false,
            wb: false,
            clip: false,
            response: false,
        }
    }

    /// The lowest code above the encoding floor: an uncensored output below the clip's image
    /// `c(0; k)` of the floor.
    fn near_black(image: &FitImage) -> [f32; 3] {
        let space = crate::problem::space_of(image.samples.header().output_space);
        [space.decode(1.0 / 255.0) as f32; 3]
    }

    fn pulls_below_the_floor(
        sample: &crate::problem::Sample,
        space: looklab_color::RgbSpace,
    ) -> bool {
        let floor = looklab_model::clip::soft_clip_derivatives(0.0, CLIP_K).value;
        let floor_xyz = space.rgb_linear_to_xyz(looklab_color::Rgb::from_array([floor; 3]));
        let floor_j = looklab_model::solve::ucs_of_xyz(floor_xyz).j;
        !sample.observation.censored() && sample.target.ucs.j < floor_j
    }

    /// One image whose near-black rows pull the tone black point down.
    fn fixture() -> (Vec<FitImage>, Vec<RowModel<'static>>, FitOptions) {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed: SEED,
            images: 1,
            samples_per_image: 96,
            noise_ucs: 0.5,
            clip_k: CLIP_K,
            ..crate::synth::SynthConfig::default()
        });
        let image = &data.images[0];
        let near_black = near_black(image);
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        for _ in 0..24 {
            in_rgb.push([1.0e-6, 1.04e-6, 1.04e-6]);
            out_rgb.push(near_black);
            density.push(1.0);
            flags.push(looklab_samples::SampleFlags::NONE);
        }
        header.n = in_rgb.len() as u32;
        let samples = looklab_samples::SampleSet::new(header, in_rgb, out_rgb, density, flags)
            .expect("fixture samples");
        let mut image = image.clone();
        image.samples = samples.into();
        let rows = vec![RowModel {
            group: 0,
            model: None,
            clip_k: CLIP_K,
            firmware: [0.0; 2],
            eligible_transform: image.transform,
            eligible_hint: image.exposure_hint,
        }];
        let options = FitOptions {
            seed: SEED,
            max_samples_per_image: usize::MAX,
            hessian_samples: usize::MAX,
            run_gcv: false,
            fit_residual: true,
            ..FitOptions::default()
        };
        (vec![image], rows, options)
    }

    fn assert_feasible(
        images: &[FitImage],
        rows: &[RowModel<'_>],
        options: &FitOptions,
        theta: &[f64],
    ) {
        let problem = Problem::new_with_rows(images, rows, options).expect("problem");
        let params = Params {
            layout: problem.layout.clone(),
            theta: theta.to_vec(),
        };
        let pass = problem.pass(
            &params,
            frozen(),
            &mut Vec::new(),
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        assert!(
            !pass.infeasible,
            "the returned look state must stay inside the evaluator domain"
        );
    }

    #[test]
    fn response_evidence_distinguishes_recipe_only_from_pinned_capture() {
        use looklab_model::realization::{ControlValue, EvidenceKind};
        let (mut images, rows, options) = fixture();
        let schema = looklab_schema::validate_control_schema(include_str!(
            "../../../data/bodies/fujifilm-x-t5.yaml"
        ))
        .unwrap();
        let sim = looklab_schema::SimKey::new("classic_chrome").unwrap();
        let model = ControlResponseModel::zeroed(&schema, 1, &sim, 1).unwrap();
        let key = looklab_schema::ControlKey::new("shadow_tone").unwrap();
        let capture = crate::CaptureId::Rerender {
            credential: [1; 16],
            group: [2; 16],
        };
        images[0].capture_id = Some(capture);
        images[0].settings = crate::Settings::default();
        images[0].settings.set(key.clone(), ControlValue::Step(0));
        let mut mixed = images[0].clone();
        mixed.intent = ImageIntent::Recipe;
        mixed.settings.set(key.clone(), ControlValue::Step(1));
        let mut recipe_only = mixed.clone();
        recipe_only.capture_id = Some(crate::CaptureId::Image([3; 16]));
        let mut only = recipe_only.clone();
        only.settings.set(key.clone(), ControlValue::Step(2));
        images.extend([mixed, recipe_only, only]);
        let problem = Problem::new_with_rows(&images, &vec![rows[0]; 4], &options).unwrap();
        let support = build_support(&model, &problem);
        let evidence = &support.observed(&key).unwrap().evidence;
        let kind = |step| {
            evidence
                .iter()
                .find(|entry| entry.value == ControlValue::Step(step))
                .unwrap()
                .kind
        };
        assert_eq!(kind(0), EvidenceKind::Pinned);
        assert_eq!(kind(1), EvidenceKind::Pinned);
        assert_eq!(kind(2), EvidenceKind::RecipeOnly);
    }

    #[test]
    fn common_initial_nuisance_shift_does_not_translate_the_look() {
        let (images, rows, mut options) = fixture();
        options.max_sweeps = 2;
        options.fit_residual = false;
        let hint = images[0].exposure_hint;
        let fit = |shift| {
            let mut remaining = f64::MAX;
            run_look_only_rows(
                &images,
                &options,
                None,
                CLIP_K,
                &rows,
                None,
                None,
                Some(&[[hint + shift, 0.0, 0.0]]),
                None,
                None,
                true,
                &[],
                &mut remaining,
                ProbeRequest::Defer(&mut None),
            )
            .expect("conditional Look")
        };
        let original = fit(0.0);
        let shifted = fit(0.3);
        let probe = looklab_model::probes::v1()
            .probes
            .into_iter()
            .find(|probe| probe.id.as_str() == "gray-s+0.00")
            .unwrap();
        let movement = looklab_color::ucs::delta_e_ucs(
            original.look.eval(probe.xyz),
            shifted.look.eval(probe.xyz),
        );
        assert!(
            movement < 1e-8,
            "common nuisance shift moved mid-grey by {movement}"
        );
        let problem = Problem::new_with_rows(&images, &rows, &options).unwrap();
        for result in [original, shifted] {
            assert!((result.theta[problem.layout.image(0).start] - hint).abs() < 1e-10);
        }
    }

    #[test]
    fn fewer_independent_captures_increase_the_published_origin_uncertainty() {
        let (mut images, rows, options) = fixture();
        images.push(images[0].clone());
        let rows = vec![rows[0]; 2];
        let independent = Problem::new_with_rows(&images, &rows, &options).unwrap();
        let params = initial_params(&independent, &options);
        let lambdas = options.initial_lambdas;
        let (many, _, _) =
            look_only_probes(&independent, &params, &lambdas, None, &options, None, None).unwrap();
        let samples = &images[0].samples;
        let mut header = samples.header().clone();
        header.rerender_group = Some(looklab_samples::RerenderGroupId::new([2; 16]));
        let samples = std::sync::Arc::new(
            looklab_samples::SampleSet::new(
                header,
                samples.in_rgb().to_vec(),
                samples.out_rgb().to_vec(),
                samples.density_w().to_vec(),
                samples.flags().to_vec(),
            )
            .unwrap(),
        );
        for image in &mut images {
            image.samples = samples.clone();
        }
        let rerenders = Problem::new_with_rows(&images, &rows, &options).unwrap();
        let (few, _, _) =
            look_only_probes(&rerenders, &params, &lambdas, None, &options, None, None).unwrap();
        assert!(few.exposure_origin_sd.unwrap().get() > many.exposure_origin_sd.unwrap().get());
        assert_eq!(
            few.exposure_origin_sd.unwrap().get(),
            options.exposure_prior_sd
        );
    }

    #[test]
    fn a_stage_exit_step_that_leaves_the_domain_is_dropped() {
        let (images, rows, options) = fixture();
        let problem = Problem::new_with_rows(&images, &rows, &options).expect("problem");
        let space = crate::problem::space_of(images[0].samples.header().output_space);
        assert!(
            problem
                .samples
                .iter()
                .any(|sample| pulls_below_the_floor(sample, space)),
            "the fixture must retain a near-black row below the clip's floor image"
        );
        let mut remaining = f64::MAX;
        let result = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            None,
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("the look solve must reject the domain-exiting step instead of failing");
        assert_feasible(&images, &rows, &options, &result.theta);
    }

    #[test]
    fn deferred_probes_match_the_computed_probes() {
        let (images, rows, options) = fixture();
        let mut remaining = f64::MAX;
        let computed = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            None,
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("computed probes");
        let mut remaining = f64::MAX;
        let mut deferred = None;
        let deferred_result = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            None,
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Defer(&mut deferred),
        )
        .expect("deferred probes");
        let inputs = deferred.expect("deferred inputs");
        let probes = inputs
            .compute(None, &options, None)
            .expect("deferred probe values");
        assert_eq!(computed.probes, probes);
        assert_eq!(computed.density, deferred_result.density);
    }

    #[test]
    fn an_infeasible_seed_state_reports_an_entry_out_of_domain() {
        let (images, rows, options) = fixture();
        let problem = Problem::new_with_rows(&images, &rows, &options).expect("problem");
        let mut theta = initial_params(&problem, &options).theta;
        theta[problem.layout.tone_c0] += 1.0e6;
        let seed = seed_look_only_params(
            &problem,
            &options,
            None,
            CLIP_K,
            &rows,
            Some(&theta),
            None,
            &[],
        )
        .expect("seed params");
        let pass = problem.pass(
            &seed,
            frozen(),
            &mut Vec::new(),
            false,
            false,
            false,
            IntentFilter::NativeOnly,
        );
        assert!(
            pass.infeasible,
            "the control seed state must be outside the evaluator domain"
        );
        let mut remaining = f64::MAX;
        let error = match run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            Some(&theta),
            None,
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        ) {
            Ok(_) => panic!("a state that is infeasible before any step must still fail"),
            Err(error) => error,
        };
        assert!(
            matches!(error, FitError::EntryOutOfDomain),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_warm_visit_is_refinement_only() {
        let (images, rows, options) = fixture();
        let mut remaining = f64::MAX;
        let cold = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            None,
            None,
            None,
            false,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("cold look solve");
        let mut remaining = f64::MAX;
        let warm = run_look_only_rows(
            &images,
            &options,
            Some(&cold.look),
            CLIP_K,
            &rows,
            None,
            Some(&cold.theta),
            None,
            Some(cold.lambdas),
            cold.final_state,
            false,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("warm look solve");
        assert!(
            warm.evaluations < cold.evaluations,
            "the warm visit ran the cold stages: warm {} cold {}",
            warm.evaluations,
            cold.evaluations
        );
    }

    #[test]
    fn a_free_nuisance_visit_moves_exposure_and_wb() {
        let (images, rows, options) = fixture();
        let initial = vec![[0.2_f64, 0.1, -0.1]];
        let mut remaining = f64::MAX;
        let result = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            Some(&initial),
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("free-nuisance look solve");
        let layout = Problem::new_with_rows(&images, &rows, &options)
            .expect("problem")
            .layout
            .clone();
        let columns = layout.image(0);
        let moved = (result.theta[columns.start] - initial[0][0]).abs()
            + (result.theta[columns.start + 1] - initial[0][1]).abs()
            + (result.theta[columns.start + 2] - initial[0][2]).abs();
        assert!(moved > 1e-6, "the Look solve did not move the nuisances");
    }

    /// The rows' near-black target pulls the tone black point down; the neutral stage's own
    /// passes skip them.
    fn append_chromatic_rows(image: &mut FitImage, count: usize) {
        let near_black = near_black(image);
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        for _ in 0..count {
            in_rgb.push([2.0e-3, 1.0e-3, 1.0e-3]);
            out_rgb.push(near_black);
            density.push(1.0);
            flags.push(looklab_samples::SampleFlags::NONE);
        }
        header.n = in_rgb.len() as u32;
        image.samples = looklab_samples::SampleSet::new(header, in_rgb, out_rgb, density, flags)
            .expect("fixture samples")
            .into();
    }

    #[test]
    fn a_residual_pin_that_leaves_the_domain_is_dropped() {
        let (images, rows, options) = fixture();
        let problem = Problem::new_with_rows(&images, &rows, &options).expect("problem");
        let base = looklab_model::Look::colorimetric_spline().expect("colorimetric spline");
        let outside = crate::hierarchical::firmware_look(&base, [-0.5, 0.0]);
        let mut params = seed_look_only_params(
            &problem,
            &options,
            Some(&outside),
            CLIP_K,
            &rows,
            None,
            None,
            &[],
        )
        .expect("seed params");
        params.theta[problem.layout.residual.start] = 0.1;
        let before = params.theta.clone();
        let mask = ResidualMask::from_samples(&[]);
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        let feasible = pin_residual_trial(
            &problem,
            &mut params,
            &mask,
            &mut FeasibilityBudget::Remaining(&mut remaining),
            &mut evaluations,
        )
        .expect("pin trial");
        assert!(!feasible, "the pinned state outside the domain is rejected");
        assert_eq!(params.theta, before, "the rejected pin is not kept");
    }

    #[test]
    fn a_residual_pin_that_stays_inside_the_domain_is_kept() {
        let (images, rows, options) = fixture();
        let problem = Problem::new_with_rows(&images, &rows, &options).expect("problem");
        let mut params =
            seed_look_only_params(&problem, &options, None, CLIP_K, &rows, None, None, &[])
                .expect("seed params");
        params.theta[problem.layout.residual.start] = 1.0e-6;
        let mask = ResidualMask::from_samples(&[]);
        let mut remaining = f64::MAX;
        let mut evaluations = 0usize;
        let feasible = pin_residual_trial(
            &problem,
            &mut params,
            &mask,
            &mut FeasibilityBudget::Remaining(&mut remaining),
            &mut evaluations,
        )
        .expect("pin trial");
        assert!(feasible, "the pin inside the domain is kept");
        assert_eq!(
            params.theta[problem.layout.residual.start], 0.0,
            "the accepted pin removed the residual coordinate"
        );
        assert!(evaluations > 0, "the pin trial ran a feasibility pass");
    }

    #[test]
    fn a_neutral_stage_step_that_leaves_the_domain_on_a_chromatic_row_is_dropped() {
        let (mut images, rows, options) = fixture();
        append_chromatic_rows(&mut images[0], 24);
        let problem = Problem::new_with_rows(&images, &rows, &options).expect("problem");
        let space = crate::problem::space_of(images[0].samples.header().output_space);
        assert!(
            problem
                .samples
                .iter()
                .any(|sample| !sample.neutral && pulls_below_the_floor(sample, space)),
            "the fixture must retain a chromatic near-black row below the clip's floor image"
        );
        let mut remaining = f64::MAX;
        let result = run_look_only_rows(
            &images,
            &options,
            None,
            CLIP_K,
            &rows,
            None,
            None,
            None,
            None,
            None,
            true,
            &[],
            &mut remaining,
            ProbeRequest::Compute,
        )
        .expect("the neutral stage must reject the domain-exiting step");
        assert_feasible(&images, &rows, &options, &result.theta);
    }
}

#[cfg(all(test, feature = "synth"))]
mod nuisance_curvature_tests {
    use super::*;
    use crate::synth::{SynthConfig, dataset};

    fn active() -> ActiveColumns {
        ActiveColumns {
            image: true,
            mode: false,
            wb: true,
            clip: false,
            response: false,
        }
    }

    fn image_blocks(layout: &Layout, problem: &Problem) -> Vec<BlockAcc> {
        let mut blocks: Vec<BlockAcc> = (0..problem.images.len())
            .map(|index| make_image_block(layout, index, active()))
            .collect();
        for block in &mut blocks {
            block.reset();
        }
        blocks
    }

    #[test]
    fn exact_nuisance_curvature_matches_gradient_differences() {
        let data = dataset(&SynthConfig {
            images: 2,
            samples_per_image: 64,
            ..SynthConfig::default()
        });
        let options = FitOptions {
            fit_residual: false,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let layout = problem.layout.clone();
        let mut params = params_from_look(&problem, &data.truth);
        for (index, nuisance) in data.nuisances.iter().enumerate() {
            let range = layout.image(index);
            params.theta[range.start] = nuisance.exposure;
            params.theta[range.start + 1] = nuisance.wb_log_r;
            params.theta[range.start + 2] = nuisance.wb_log_b;
        }
        params.theta[layout.clip] = crate::layout::clip_coordinate(data.clip_k);
        let mut blocks = image_blocks(&layout, &problem);
        let pass = problem.pass_with_retained_analytic_rows(
            &params,
            active(),
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
            HessianRows::All,
        );
        let exact = exact_nuisance_curvature(&layout, &blocks, &pass);
        let mut streamed_blocks = image_blocks(&layout, &problem);
        let streamed = problem.pass_with_analytic_rows(
            &params,
            active(),
            &mut streamed_blocks,
            false,
            false,
            false,
            IntentFilter::All,
            HessianRows::All,
        );
        let streamed_exact = exact_nuisance_curvature(&layout, &streamed_blocks, &streamed);
        assert_eq!(
            streamed_exact
                .iter()
                .flatten()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
            exact
                .iter()
                .flatten()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>(),
        );
        let step = 1e-5;
        let gradient = |params: &Params, image: usize| {
            let mut blocks = image_blocks(&layout, &problem);
            let _ = problem.pass(
                params,
                active(),
                &mut blocks,
                false,
                false,
                false,
                IntentFilter::All,
            );
            blocks[image].gradient.clone()
        };
        let mut worst = 0.0_f64;
        for (image, block) in blocks.iter().enumerate() {
            let n = block.len();
            for coordinate in 0..n {
                let global = block.params[coordinate];
                let mut plus = params.clone();
                let mut minus = params.clone();
                plus.theta[global] += step;
                minus.theta[global] -= step;
                let plus = gradient(&plus, image);
                let minus = gradient(&minus, image);
                for other in 0..n {
                    let numerical = (plus[other] - minus[other]) / (2.0 * step);
                    let analytic = exact[image][coordinate * n + other];
                    let scale = analytic.abs().max(numerical.abs()).max(1.0);
                    let error = (analytic - numerical).abs() / scale;
                    worst = worst.max(error);
                    assert!(
                        error < 1e-4,
                        "image {image} coordinate {coordinate} row {other}: analytic {analytic:.9e} numerical {numerical:.9e} error {error:.3e}"
                    );
                }
            }
        }
        eprintln!("exact nuisance curvature worst relative error {worst:.3e}");
    }

    #[test]
    fn jacobi_eigen_3_recovers_eigenpairs() {
        let matrix = [[4.0_f64, 1.0, 2.0], [1.0, 3.0, 0.0], [2.0, 0.0, 5.0]];
        let (values, vectors) = jacobi_eigen_3(matrix);
        for (column, value) in values.iter().enumerate() {
            for row in 0..3 {
                let mut applied = 0.0;
                for k in 0..3 {
                    applied += matrix[row][k] * vectors[k][column];
                }
                assert!(
                    (applied - value * vectors[row][column]).abs() < 1e-10,
                    "row {row} column {column}: {applied} vs {}",
                    value * vectors[row][column]
                );
            }
        }
        for i in 0..3 {
            for j in 0..3 {
                let mut dot = 0.0;
                for k in 0..3 {
                    dot += vectors[k][i] * vectors[k][j];
                }
                let expected = if i == j { 1.0 } else { 0.0 };
                assert!(
                    (dot - expected).abs() < 1e-10,
                    "orthogonality {i} {j}: {dot}"
                );
            }
        }
    }

    #[test]
    fn trust_region_step_3_handles_newton_boundary_and_hard_case() {
        let (step, predicted) = trust_region_step_3(
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [10.0, 0.0, 0.0],
            1.0,
        )
        .expect("boundary step");
        assert!((step[0] + 1.0).abs() < 1e-9 && step[1] == 0.0 && step[2] == 0.0);
        assert!((predicted - 9.5).abs() < 1e-9, "predicted {predicted}");

        let (step, _) = trust_region_step_3(
            [[2.0, 0.0, 0.0], [0.0, 3.0, 0.0], [0.0, 0.0, 5.0]],
            [1.0, 1.0, 1.0],
            10.0,
        )
        .expect("Newton step");
        assert!((step[0] + 0.5).abs() < 1e-9);
        assert!((step[1] + 1.0 / 3.0).abs() < 1e-9);
        assert!((step[2] + 0.2).abs() < 1e-9);

        let (step, predicted) = trust_region_step_3(
            [[-2.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [0.0, 0.0, 1.0],
            1.0,
        )
        .expect("hard case");
        let norm = (step[0] * step[0] + step[1] * step[1] + step[2] * step[2]).sqrt();
        assert!((norm - 1.0).abs() < 1e-9, "hard-case norm {norm}");
        assert!(
            (step[0] - (8.0_f64 / 9.0).sqrt()).abs() < 1e-9,
            "step {step:?}"
        );
        assert!(
            (predicted - 7.0 / 6.0).abs() < 1e-9,
            "predicted {predicted}"
        );
    }

    #[test]
    fn an_unusable_trial_shrinks_its_own_radius() {
        let radius = 2.0;
        let shrunk = adapt_radius(radius, f64::NEG_INFINITY, 1.0, false);
        assert_eq!(shrunk, 0.5);
        let twice = adapt_radius(shrunk, f64::NEG_INFINITY, 1.0, false);
        assert!(
            twice < shrunk,
            "the repeated unusable trial must shrink again"
        );
        assert_eq!(adapt_radius(radius, 1.0, 1.0, true), 4.0);
        assert_eq!(adapt_radius(radius, 0.5, 1.0, false), 2.0);
    }

    #[test]
    fn an_infeasible_state_marks_its_image_cost_infinite() {
        let data = dataset(&SynthConfig {
            images: 2,
            samples_per_image: 32,
            ..SynthConfig::default()
        });
        let options = FitOptions {
            fit_residual: false,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        let mut params = params_from_look(&problem, &data.truth);
        params.theta[problem.layout.tone_c0] += 1.0e6;
        let mut blocks = image_blocks(&problem.layout, &problem);
        let pass = problem.pass(
            &params,
            active(),
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::All,
        );
        assert!(pass.infeasible);
        assert!(
            pass.image_cost.iter().any(|value| value.is_infinite()),
            "an unusable image must set its own cost to infinity: {:?}",
            pass.image_cost
        );
    }
}

#[cfg(all(test, feature = "synth"))]
mod component_solve_tests {
    use super::*;

    fn row(
        columns: Vec<(u32, [f64; 3])>,
        image: Option<u32>,
        weight: f64,
        robust: f64,
        penalty: [[f64; DOMAIN_AXES]; DOMAIN_AXES],
    ) -> JointRow {
        let n = columns.len();
        let axes: Vec<[f64; DOMAIN_AXES]> = (0..n)
            .map(|index| {
                let mut axis = [0.0; DOMAIN_AXES];
                axis[0] = 0.1 * (index as f64 + 1.0);
                axis
            })
            .collect();
        JointRow {
            columns,
            image,
            residual_columns: Vec::new(),
            weight,
            observed: crate::observation::PositiveObserved::IDENTITY,
            robust_terms: (0..n).map(|index| 0.1 * (index as f64) - 0.05).collect(),
            robust,
            penalty: JointRowPenalty::from_arrays(&axes, &penalty, &penalty),
            second: None,
        }
    }

    fn small_model() -> JointModel<'static> {
        let rows = vec![
            row(
                vec![
                    (0, [1.0, 0.2, 0.0]),
                    (4, [0.5, 0.0, 0.0]),
                    (7, [0.3, 0.0, 0.0]),
                    (8, [0.0, 0.4, 0.0]),
                ],
                Some(0),
                1.5,
                0.2,
                {
                    let mut penalty = [[0.0; DOMAIN_AXES]; DOMAIN_AXES];
                    penalty[0][0] = 0.1;
                    penalty
                },
            ),
            row(
                vec![
                    (1, [0.0, 1.0, 0.0]),
                    (5, [0.0, 0.6, 0.0]),
                    (9, [0.2, 0.0, 0.0]),
                    (10, [0.0, 0.0, 0.5]),
                ],
                Some(1),
                1.2,
                -0.1,
                {
                    let mut penalty = [[0.0; DOMAIN_AXES]; DOMAIN_AXES];
                    penalty[1][1] = 0.2;
                    penalty
                },
            ),
            row(
                vec![
                    (2, [0.4, 0.0, 0.0]),
                    (6, [0.1, 0.2, 0.0]),
                    (4, [0.2, 0.0, 0.0]),
                ],
                None,
                0.8,
                0.05,
                {
                    let mut penalty = [[0.0; DOMAIN_AXES]; DOMAIN_AXES];
                    penalty[2][2] = 0.15;
                    penalty
                },
            ),
            row(
                vec![
                    (3, [0.0, 0.0, 0.7]),
                    (0, [0.1, 0.0, 0.0]),
                    (5, [0.0, 0.3, 0.0]),
                ],
                None,
                1.0,
                0.0,
                [[0.0; DOMAIN_AXES]; DOMAIN_AXES],
            ),
        ];
        let dim = 11;
        let fixed = vec![1.0_f64; dim];
        let rhs = vec![1.0, -0.5, 0.2, 0.7, -0.3, 0.4, -0.6, 0.1, -0.2, 0.3, -0.4];
        JointModelParts {
            images: vec![vec![7, 8], vec![9, 10]],
            globals: (0..dim).collect(),
            rows,
            rhs,
            fixed: fixed.clone(),
            floor: fixed,
            penalty: vec![
                (0, 1, 0.3),
                (1, 0, 0.3),
                (4, 5, 0.2),
                (5, 4, 0.2),
                (0, 4, 0.15),
                (4, 0, 0.15),
            ],
            penalty_diagonal: {
                let mut diagonal = vec![0.0; dim];
                diagonal[0] = 1.3;
                diagonal[1] = 1.3;
                diagonal[4] = 1.2;
                diagonal[5] = 1.2;
                diagonal
            },
            data_diagonal: vec![1.0; dim],
            groups: vec![
                JointGroup {
                    start: 0,
                    matrix: vec![2.0, 0.1, 0.1, 2.0],
                },
                JointGroup {
                    start: 2,
                    matrix: vec![1.5, 0.0, 0.0, 1.5],
                },
            ],
            outer_count: 4,
            border_count: 3,
            image_width: 2,
            robust: false,
            second: false,
        }
        .into_model()
        .expect("small joint model")
    }

    #[test]
    fn joint_solve_matches_a_dense_reference() {
        let model = small_model();
        let dim = model.dim;
        let mut dense = vec![0.0_f64; dim * dim];
        let mut column = vec![0.0_f64; dim];
        for index in 0..dim {
            let mut unit = vec![0.0_f64; dim];
            unit[index] = 1.0;
            model.apply_positive(&unit, &mut column);
            for row in 0..dim {
                dense[row * dim + index] = column[row];
            }
        }
        let mut reference = dense.clone();
        assert!(factor_in_place(&mut reference, dim));
        let mut expected = model.rhs.clone();
        solve_in_place(&reference, dim, &mut expected);
        let solve = JointSolve::new(&model, 0.0).expect("factorization");
        let solution = solve.solve(&model, 1e-12, None, None).expect("joint solve");
        let scale = expected
            .iter()
            .fold(0.0_f64, |scale, value| scale.max(value.abs()));
        let error = solution
            .delta
            .iter()
            .zip(&expected)
            .fold(0.0_f64, |error, (actual, expected)| {
                error.max((actual - expected).abs())
            });
        let mut residual = vec![0.0_f64; dim];
        for row in 0..dim {
            for column in 0..dim {
                residual[row] += dense[row * dim + column] * solution.delta[column];
            }
            residual[row] -= model.rhs[row];
        }
        let residual_error = residual
            .iter()
            .fold(0.0_f64, |error, value| error.max(value.abs()));
        assert!(
            error <= 1e-8 * scale.max(1.0),
            "joint solve error {error:.3e} residual {residual_error:.3e} scale {scale:.3e}"
        );
    }
}

/// Residual-only storage must reproduce every retained-reference contraction at
/// zero, partial and full derivative budgets.
#[cfg(all(test, feature = "synth"))]
mod residual_stream_tests {
    use super::*;

    const BUDGETS: [usize; 3] = [0, 40 * 1024, crate::row_cache::DERIVATIVE_CACHE_BYTES];

    fn bits(values: &[f64]) -> Vec<u64> {
        values.iter().map(|value| value.to_bits()).collect()
    }

    fn stage_residual_blocks(problem: &Problem) -> Vec<BlockAcc> {
        let active = ActiveColumns::ALL;
        vec![
            make_look_block(&problem.layout, active),
            make_block(problem, BlockKind::Residual, active),
        ]
    }

    struct Fixture {
        problem: Problem,
        params: Params,
        reference: PassOutput,
        reference_mask: ResidualMask,
        reference_diagonal: Vec<f64>,
        theta: Vec<f64>,
        hessian_scale: f64,
    }

    fn fixture(budget: usize) -> Fixture {
        let data = crate::synth::dataset(&crate::synth::SynthConfig {
            seed: 0x5eed_7101,
            images: 2,
            samples_per_image: 24,
            noise_ucs: 0.5,
            ..crate::synth::SynthConfig::default()
        });
        let options = FitOptions {
            fit_residual: true,
            ..FitOptions::default()
        };
        let problem = Problem::new_with(&data.images, None, &options).expect("problem");
        problem.set_cache_budget_for_test(budget);
        let mut params = initial_params(&problem, &options);
        let mut blocks = stage_residual_blocks(&problem);
        let reference = problem.pass_with_retained_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            false,
            true,
        );
        assert!(!reference.infeasible, "retained reference is infeasible");
        assert!(
            !reference.residual_samples.is_empty(),
            "synthetic fixture has no residual samples"
        );
        let reference_mask = ResidualMask::from_samples(&reference.residual_samples);
        assert!(
            reference_mask.free().iter().any(|free| *free),
            "synthetic fixture has no free residual coordinates"
        );
        let residual_range = problem.layout.residual.clone();
        for (index, free) in reference_mask.free().iter().enumerate() {
            params.theta[residual_range.start + index] = if *free {
                0.05 + 0.01 * (index % 7) as f64
            } else {
                0.0
            };
        }
        drop(reference);
        drop(blocks);
        let mut blocks = stage_residual_blocks(&problem);
        let reference = problem.pass_with_retained_rows(
            &params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            true,
            true,
        );
        assert!(!reference.infeasible && reference.cost.is_finite());
        let reference_mask = ResidualMask::from_samples(&reference.residual_samples);
        let reference_diagonal = residual_diagonal(&reference.residual_samples);
        let theta = params.theta[residual_range].to_vec();
        let hessian_scale =
            reference.active_samples.max(1) as f64 / reference.hessian_rows.max(1) as f64;
        Fixture {
            problem,
            params,
            reference,
            reference_mask,
            reference_diagonal,
            theta,
            hessian_scale,
        }
    }

    fn ordinary_pass(f: &Fixture) -> PassOutput {
        let mut blocks = stage_residual_blocks(&f.problem);
        streamed_pass(
            &f.problem,
            &f.params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            HessianRows::All,
            crate::problem::CurvatureMode::GaussNewton,
        )
    }

    fn residual_only_pass(f: &Fixture) -> PassOutput {
        let mut blocks = stage_residual_blocks(&f.problem);
        residual_pass(
            &f.problem,
            &f.params,
            ActiveColumns::ALL,
            &mut blocks,
            false,
            false,
            false,
            IntentFilter::NativeOnly,
            HessianRows::All,
        )
    }

    fn compare_operators(f: &Fixture, candidate: &PassOutput, label: &str) {
        assert!(!candidate.infeasible, "{label} candidate is infeasible");
        let candidate_residuals = ResidualSamples::from_pass(candidate);
        let candidate_mask = ResidualSamples::from_pass(candidate).mask();
        assert_eq!(
            f.reference_mask.free(),
            candidate_mask.free(),
            "{label} support mask"
        );
        let candidate_diagonal = candidate_residuals.diagonal();
        assert_eq!(
            bits(&f.reference_diagonal),
            bits(&candidate_diagonal),
            "{label} residual diagonal"
        );
        let reference_gradient =
            residual_gradient(&ResidualSamples::Slice(&f.reference.residual_samples))
                .expect("retained residual gradient");
        let candidate_gradient =
            residual_gradient(&candidate_residuals).expect("streamed residual gradient");
        assert_eq!(
            bits(&reference_gradient.0),
            bits(&candidate_gradient.0),
            "{label} residual gradient"
        );
        assert_eq!(
            reference_gradient.1.to_bits(),
            candidate_gradient.1.to_bits(),
            "{label} residual rss"
        );
        let lambda = 0.3;
        let reference_step = residual_step(
            &f.reference,
            &f.theta,
            lambda,
            1e-2,
            f.hessian_scale,
            StepLimit::WholeStep,
            &f.reference_mask,
        );
        let candidate_step = residual_step(
            candidate,
            &f.theta,
            lambda,
            1e-2,
            f.hessian_scale,
            StepLimit::WholeStep,
            &candidate_mask,
        );
        assert!(
            candidate_step.iter().all(|value| value.is_finite())
                && candidate_step.iter().any(|value| *value != 0.0),
            "{label} residual step must be finite and nonzero"
        );
        assert_eq!(
            bits(&reference_step),
            bits(&candidate_step),
            "{label} residual step"
        );
        let space = ResidualSpace::new(&f.reference_mask, 2.0 * lambda);
        let mut direction = vec![0.0_f64; RESIDUAL_COEFS];
        for (index, free) in f.reference_mask.free().iter().enumerate() {
            if *free {
                direction[index] = 0.25 + 0.05 * (index % 5) as f64;
            }
        }
        let identity = identity_weight(BlockKind::Residual);
        let mut reference_product = vec![0.0_f64; RESIDUAL_COEFS];
        let mut candidate_product = vec![0.0_f64; RESIDUAL_COEFS];
        space.apply(
            &ResidualSamples::Slice(&f.reference.residual_samples),
            &direction,
            &mut reference_product,
            f.hessian_scale,
            identity,
        );
        space.apply(
            &candidate_residuals,
            &direction,
            &mut candidate_product,
            f.hessian_scale,
            identity,
        );
        assert!(
            candidate_product.iter().all(|value| value.is_finite())
                && candidate_product.iter().any(|value| *value != 0.0),
            "{label} residual product must be finite and nonzero"
        );
        assert_eq!(
            bits(&reference_product),
            bits(&candidate_product),
            "{label} residual curvature product"
        );
    }

    #[test]
    fn residual_operators_match_retained_reference_across_cache_budgets() {
        for budget in BUDGETS {
            let mut f = fixture(budget);
            let ordinary = ordinary_pass(&f);
            compare_operators(&f, &ordinary, "ordinary source");
            drop(ordinary);
            let streamed = residual_only_pass(&f);
            compare_operators(&f, &streamed, "residual source");
            // Caller mutation must not change the captured linearization.
            ResidualSamples::from_pass(&streamed).release_cache();
            for value in &mut f.params.theta {
                *value += 0.01;
            }
            let mut regenerated = vec![0.0_f64; RESIDUAL_COEFS];
            let complete = ResidualSamples::from_pass(&streamed).visit(&mut |sample| {
                add_residual_diagonal(sample, &mut regenerated);
                true
            });
            assert!(complete, "budget {budget} residual regeneration failed");
            assert_eq!(
                bits(&f.reference_diagonal),
                bits(&regenerated),
                "budget {budget} frozen residual regeneration"
            );
        }
    }
}
