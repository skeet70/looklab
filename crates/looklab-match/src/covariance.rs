// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeMap;

use looklab_color::Xyz;
use looklab_model::file::{
    MissingResponseCovariance, RESPONSE_PRIOR_PRECISION, ResponseCovarianceAbsence,
};
use looklab_model::realization::LayerDelta;
use looklab_model::realization::{
    ControlResponseModel, ControlValue, ResponseComponent, ResponseParamId, Settings,
};
use looklab_model::{CoefTerm, Look, LookInput, realization};
use serde::{Deserialize, Serialize};

use crate::error::{MatchError, Result};
use crate::metric::ScoringMetric;
use crate::model::MatchModel;

pub const MAX_RANK: usize = 20;

/// Sparse additive delta over `Look::coef_vector`, sorted by coefficient index.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SparseDelta {
    pub terms: Vec<(usize, f64)>,
}

impl SparseDelta {
    pub fn from_entries(mut entries: Vec<(usize, f64)>) -> Self {
        entries.retain(|(_, value)| *value != 0.0 && value.is_finite());
        entries.sort_by_key(|entry| entry.0);
        let mut merged: Vec<(usize, f64)> = Vec::with_capacity(entries.len());
        for (index, value) in entries {
            match merged.last_mut() {
                Some((last, total)) if *last == index => *total += value,
                _ => merged.push((index, value)),
            }
        }
        merged.retain(|(_, value)| *value != 0.0);
        Self { terms: merged }
    }

    pub fn project(&self, jacobian: &[CoefTerm]) -> [f64; 3] {
        let mut out = [0.0_f64; 3];
        let mut cursor = 0;
        for term in jacobian {
            while cursor < self.terms.len() && self.terms[cursor].0 < term.index {
                cursor += 1;
            }
            if cursor < self.terms.len() && self.terms[cursor].0 == term.index {
                for (slot, derivative) in out.iter_mut().zip(term.derivative.iter()) {
                    *slot += self.terms[cursor].1 * derivative;
                }
                cursor += 1;
            }
        }
        out
    }

    pub fn project_checked(&self, jacobian: &[CoefTerm]) -> Option<[f64; 3]> {
        let out = self.project(jacobian);
        out.iter().all(|value| value.is_finite()).then_some(out)
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CovTerm {
    pub eigenvalue: f64,
    pub delta: SparseDelta,
    /// Logarithmic camera-space gain in R and B.
    pub wb: [f64; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub struct CovarianceGroup {
    pub key: looklab_schema::ControlKey,
    pub value: ControlValue,
    pub terms: Vec<CovTerm>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CovarianceFormat {
    #[serde(rename = "looklab-crm-cov/1")]
    V1,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CovarianceFile {
    pub format: CovarianceFormat,
    pub parameter_ids: Vec<ResponseParamId>,
    /// Row-major over `parameter_ids`.
    pub covariance: Vec<f64>,
    #[serde(default)]
    pub uncertainty_method: looklab_model::file::ProbeUncertaintyMethod,
    #[serde(default)]
    pub calibration_covariance: looklab_model::file::CalibrationCovarianceState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingResponseCovariance>,
    #[serde(default)]
    pub band_factor: looklab_model::file::BandFactor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_covariance: Option<Vec<f64>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ControlCovariance {
    pub parameter_ids: Vec<ResponseParamId>,
    pub covariance: Vec<f64>,
    pub uncertainty_method: looklab_model::file::ProbeUncertaintyMethod,
    pub calibration_covariance: looklab_model::file::CalibrationCovarianceState,
    pub missing: Vec<MissingResponseCovariance>,
    pub band_factor: looklab_model::file::BandFactor,
    pub band_covariance: Option<Vec<f64>>,
}

impl ControlCovariance {
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let file: CovarianceFile =
            serde_json::from_slice(bytes).map_err(|error| MatchError::Schema(error.to_string()))?;
        if file.format != CovarianceFormat::V1 {
            return Err(MatchError::Schema("covariance format".to_string()));
        }
        let covariance = Self {
            parameter_ids: file.parameter_ids,
            covariance: file.covariance,
            uncertainty_method: file.uncertainty_method,
            calibration_covariance: file.calibration_covariance,
            missing: file.missing,
            band_factor: file.band_factor,
            band_covariance: file.band_covariance,
        };
        covariance.validate()?;
        Ok(covariance)
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let file = CovarianceFile {
            format: CovarianceFormat::V1,
            parameter_ids: self.parameter_ids.clone(),
            covariance: self.covariance.clone(),
            uncertainty_method: self.uncertainty_method,
            calibration_covariance: self.calibration_covariance,
            missing: self.missing.clone(),
            band_factor: self.band_factor,
            band_covariance: self.band_covariance.clone(),
        };
        serde_json::to_vec_pretty(&file).map_err(|error| MatchError::Schema(error.to_string()))
    }

    pub fn validate(&self) -> Result<()> {
        let n = self.parameter_ids.len();
        if self.covariance.len() != n.saturating_mul(n) {
            return Err(MatchError::Dimension(format!(
                "covariance has {} values for {n} parameters",
                self.covariance.len()
            )));
        }
        if self.covariance.iter().any(|value| !value.is_finite()) {
            return Err(MatchError::Schema("non-finite covariance".to_string()));
        }
        if let Some(band) = &self.band_covariance {
            if band.len() != self.covariance.len() {
                return Err(MatchError::Dimension(
                    "band covariance dimensions differ from covariance".to_owned(),
                ));
            }
            if band.iter().any(|value| !value.is_finite()) {
                return Err(MatchError::Schema("non-finite band covariance".to_owned()));
            }
        }
        if self
            .missing
            .iter()
            .any(|missing| !self.parameter_ids.contains(&missing.parameter))
        {
            return Err(MatchError::Schema(
                "missing response covariance parameter is not in the inventory".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn groups(
        &self,
        look: &Look,
        model: &ControlResponseModel,
    ) -> Result<Vec<CovarianceGroup>> {
        self.validate()?;
        if self.parameter_ids != model.parameter_ids() {
            return Err(MatchError::Schema(
                "covariance parameter ids do not match the control-response model".to_string(),
            ));
        }
        let n = self.parameter_ids.len();
        let missing: Vec<_> = self
            .parameter_ids
            .iter()
            .map(|id| self.missing.iter().any(|entry| &entry.parameter == id))
            .collect();
        Ok(groups_for(look, &self.parameter_ids, |first, second| {
            if missing[first] || missing[second] {
                prior_entry(first, second)
            } else {
                self.covariance[first * n + second]
            }
        }))
    }

    pub(crate) fn prior_groups(look: &Look, model: &ControlResponseModel) -> Vec<CovarianceGroup> {
        groups_for(look, &model.parameter_ids(), prior_entry)
    }

    pub(crate) fn absence(
        &self,
        model: &ControlResponseModel,
        settings: &Settings,
    ) -> Option<ResponseCovarianceAbsence> {
        self.missing
            .iter()
            .filter(|missing| {
                value_weight(
                    model,
                    settings,
                    &missing.parameter.control,
                    &missing.parameter.value,
                ) != 0.0
            })
            .map(|missing| missing.reason)
            .max_by_key(|reason| matches!(reason, ResponseCovarianceAbsence::FactorizationFailed))
    }

    pub fn from_fit(fit: looklab_fit::ControlResponseFit) -> Option<Self> {
        let estimate = fit.covariance?;
        Some(Self {
            parameter_ids: fit.parameter_ids,
            covariance: estimate.matrix,
            uncertainty_method: fit.uncertainty_method,
            calibration_covariance: if fit.uncertainty_method
                == looklab_model::file::ProbeUncertaintyMethod::Joint
            {
                looklab_model::file::CalibrationCovarianceState::Absent
            } else {
                Default::default()
            },
            missing: estimate.missing,
            band_factor: estimate.band_factor,
            band_covariance: estimate.band_matrix,
        })
    }
}

fn prior_entry(first: usize, second: usize) -> f64 {
    if first == second {
        1.0 / RESPONSE_PRIOR_PRECISION
    } else {
        0.0
    }
}

fn groups_for(
    look: &Look,
    parameter_ids: &[ResponseParamId],
    entry: impl Fn(usize, usize) -> f64,
) -> Vec<CovarianceGroup> {
    let mut buckets: BTreeMap<(looklab_schema::ControlKey, ControlValue), Vec<usize>> =
        BTreeMap::new();
    for (index, id) in parameter_ids.iter().enumerate() {
        buckets
            .entry((id.control.clone(), id.value.clone()))
            .or_default()
            .push(index);
    }

    let mut groups = Vec::with_capacity(buckets.len());
    for ((key, value), indices) in buckets {
        let size = indices.len();
        let mut block = vec![vec![0.0_f64; size]; size];
        for (row, &first) in indices.iter().enumerate() {
            for (column, &second) in indices.iter().enumerate() {
                let a = entry(first, second);
                let b = entry(second, first);
                block[row][column] = 0.5 * (a + b);
            }
        }
        let (eigenvalues, eigenvectors) = jacobi(&mut block);
        let mut order: Vec<usize> = (0..size).collect();
        order.sort_by(|left, right| eigenvalues[*right].total_cmp(&eigenvalues[*left]));
        order.truncate(MAX_RANK);
        let mut terms = Vec::new();
        for index in order {
            let eigenvalue = eigenvalues[index];
            if eigenvalue <= 0.0 {
                continue;
            }
            let mut entries = Vec::new();
            let mut wb = [0.0_f64; 2];
            for (local, &parameter) in indices.iter().enumerate() {
                let weight = eigenvectors[local][index];
                if weight == 0.0 {
                    continue;
                }
                let id = &parameter_ids[parameter];
                match id.component {
                    ResponseComponent::WbR => wb[0] += weight,
                    ResponseComponent::WbB => wb[1] += weight,
                    other => {
                        let Some(layer) = other.layer() else {
                            continue;
                        };
                        let delta = looklab_model::realization::Delta {
                            layers: vec![LayerDelta {
                                layer,
                                entries: vec![(id.feature, weight)],
                            }],
                        };
                        entries.extend(delta.coefficient_entries(look));
                    }
                }
            }
            let delta = SparseDelta::from_entries(entries);
            if delta.is_empty() && wb == [0.0, 0.0] {
                continue;
            }
            terms.push(CovTerm {
                eigenvalue,
                delta,
                wb,
            });
        }
        if !terms.is_empty() {
            groups.push(CovarianceGroup { key, value, terms });
        }
    }
    groups
}

#[allow(clippy::needless_range_loop)]
fn jacobi(matrix: &mut [Vec<f64>]) -> (Vec<f64>, Vec<Vec<f64>>) {
    let n = matrix.len();
    let mut vectors = vec![vec![0.0_f64; n]; n];
    for (index, row) in vectors.iter_mut().enumerate() {
        row[index] = 1.0;
    }
    for _ in 0..64 {
        let mut off_diagonal = 0.0_f64;
        for row in 0..n {
            for column in row + 1..n {
                off_diagonal += matrix[row][column] * matrix[row][column];
            }
        }
        if off_diagonal < 1e-24 {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                let apq = matrix[p][q];
                if apq.abs() < 1e-300 {
                    continue;
                }
                let app = matrix[p][p];
                let aqq = matrix[q][q];
                let theta = 0.5 * (aqq - app) / apq;
                let tau = if theta >= 0.0 {
                    1.0 / (theta + (1.0 + theta * theta).sqrt())
                } else {
                    -1.0 / (-theta + (1.0 + theta * theta).sqrt())
                };
                let cosine = 1.0 / (1.0 + tau * tau).sqrt();
                let sine = tau * cosine;
                for row in 0..n {
                    let mrp = matrix[row][p];
                    let mrq = matrix[row][q];
                    matrix[row][p] = cosine * mrp - sine * mrq;
                    matrix[row][q] = sine * mrp + cosine * mrq;
                }
                for column in 0..n {
                    let mp = matrix[p][column];
                    let mq = matrix[q][column];
                    matrix[p][column] = cosine * mp - sine * mq;
                    matrix[q][column] = sine * mp + cosine * mq;
                }
                for row in vectors.iter_mut() {
                    let vp = row[p];
                    let vq = row[q];
                    row[p] = cosine * vp - sine * vq;
                    row[q] = sine * vp + cosine * vq;
                }
            }
        }
    }
    let eigenvalues = (0..n).map(|index| matrix[index][index]).collect();
    (eigenvalues, vectors)
}

/// `tr Cov_pred(k,u,p)`, including the extrapolation inflation of docs/04 §2.
pub fn predicted_trace(
    model: &MatchModel,
    settings: &Settings,
    metric: ScoringMetric,
    xyz: Xyz,
) -> Result<Option<f64>> {
    let realization = model.realize(settings)?;
    trace_with(model, &realization, settings, metric, xyz)
}

/// `tr Cov_pred(k,u,p)`, or `None` where the rendered derivative is unavailable.
pub fn realized_trace(
    model: &MatchModel,
    realization: &realization::Realization,
    settings: &Settings,
    metric: ScoringMetric,
    xyz: Xyz,
) -> Result<Option<f64>> {
    trace_with(model, realization, settings, metric, xyz)
}

fn joint_trace(
    model: &MatchModel,
    covariance: &ControlCovariance,
    realization: &realization::Realization,
    settings: &Settings,
    metric: ScoringMetric,
    xyz: Xyz,
    include_band: bool,
) -> Option<(f64, f64)> {
    if covariance.absence(&model.crm, settings).is_some() {
        return None;
    }
    if !covariance
        .parameter_ids
        .iter()
        .any(|id| value_weight(&model.crm, settings, &id.control, &id.value) != 0.0)
    {
        return Some((0.0, 0.0));
    }
    let input = LookInput::new(model.input_xyz(realization, xyz));
    let jacobian = realization.look.coef_jacobian(&input);
    let render = match metric {
        ScoringMetric::LegacyPreClipV1 => None,
        ScoringMetric::RenderedPostClipV1 => {
            let pre = model.pre_clip_ucs(realization, xyz, [0.0, 0.0], 0.0);
            Some(model.output_pin(realization).render_jacobian(pre)?)
        }
    };
    let mut active = Vec::new();
    let mut wb = None;
    for (index, id) in covariance.parameter_ids.iter().enumerate() {
        let weight = value_weight(&model.crm, settings, &id.control, &id.value);
        if weight == 0.0 {
            continue;
        }
        let mut vector = match id.component {
            ResponseComponent::WbR | ResponseComponent::WbB => {
                if wb.is_none() {
                    wb = Some(wb_derivatives(model, realization, metric, xyz)?);
                }
                let (r, b, _) = wb?;
                if id.component == ResponseComponent::WbR {
                    r
                } else {
                    b
                }
            }
            component => {
                let delta = looklab_model::realization::Delta {
                    layers: vec![LayerDelta {
                        layer: component.layer()?,
                        entries: vec![(id.feature, 1.0)],
                    }],
                };
                let vector =
                    SparseDelta::from_entries(delta.coefficient_entries(&realization.look))
                        .project_checked(&jacobian)?;
                render
                    .as_ref()
                    .map_or(vector, |matrix| matrix.mul_vec(vector))
            }
        };
        for value in &mut vector {
            *value *= weight;
        }
        active.push((index, vector));
    }
    let n = covariance.parameter_ids.len();
    let mut trace = 0.0;
    let band_covariance = include_band
        .then_some(covariance.band_covariance.as_deref())
        .flatten();
    let mut band_trace = 0.0;
    for &(i, left) in &active {
        for &(j, right) in &active {
            let dot = left.iter().zip(right).map(|(a, b)| a * b).sum::<f64>();
            trace += covariance.covariance[i * n + j] * dot;
            if let Some(band) = band_covariance {
                band_trace += band[i * n + j] * dot;
            }
        }
    }
    let inflation = model.crm.support.inflation(settings);
    Some((
        trace.max(0.0) * inflation,
        band_covariance.map_or(trace, |_| band_trace).max(0.0) * inflation,
    ))
}

pub(crate) fn trace_with_band(
    model: &MatchModel,
    realization: &realization::Realization,
    settings: &Settings,
    metric: ScoringMetric,
    xyz: Xyz,
) -> Result<Option<(f64, f64)>> {
    if let Some(covariance) = &model.covariance
        && covariance.uncertainty_method == looklab_model::file::ProbeUncertaintyMethod::Joint
    {
        return Ok(joint_trace(
            model,
            covariance,
            realization,
            settings,
            metric,
            xyz,
            true,
        ));
    }
    Ok(trace_with(model, realization, settings, metric, xyz)?.map(|trace| (trace, trace)))
}

pub(crate) fn trace_with(
    model: &MatchModel,
    realization: &realization::Realization,
    settings: &Settings,
    metric: ScoringMetric,
    xyz: Xyz,
) -> Result<Option<f64>> {
    if let Some(covariance) = &model.covariance
        && covariance.uncertainty_method == looklab_model::file::ProbeUncertaintyMethod::Joint
    {
        return Ok(
            joint_trace(model, covariance, realization, settings, metric, xyz, false)
                .map(|(trace, _)| trace),
        );
    }
    if model.groups.is_empty() {
        return Ok(Some(0.0));
    }
    let mut active = false;
    for group in &model.groups {
        if value_weight(&model.crm, settings, &group.key, &group.value) != 0.0 {
            active = true;
            break;
        }
    }
    if !active {
        return Ok(Some(0.0));
    }
    let input = LookInput::new(model.input_xyz(realization, xyz));
    let jacobian = realization.look.coef_jacobian(&input);
    let render_jacobian = match metric {
        ScoringMetric::LegacyPreClipV1 => None,
        ScoringMetric::RenderedPostClipV1 => {
            let pre = model.pre_clip_ucs(realization, xyz, [0.0, 0.0], 0.0);
            match model.output_pin(realization).render_jacobian(pre) {
                Some(jacobian) => Some(jacobian),
                None => return Ok(None),
            }
        }
    };
    let mut trace = 0.0_f64;
    let mut derivatives: Option<([f64; 3], [f64; 3], [f64; 3])> = None;
    for group in &model.groups {
        let weight = value_weight(&model.crm, settings, &group.key, &group.value);
        if weight == 0.0 {
            continue;
        }
        for term in &group.terms {
            let Some(mut vector) = term.delta.project_checked(&jacobian) else {
                return Ok(None);
            };
            if let Some(render_jacobian) = &render_jacobian {
                vector = render_jacobian.mul_vec(vector);
            }
            if term.wb != [0.0, 0.0] {
                let (d_r, d_b, _) = match derivatives {
                    Some(value) => value,
                    None => {
                        let Some(value) = wb_derivatives(model, realization, metric, xyz) else {
                            return Ok(None);
                        };
                        derivatives = Some(value);
                        value
                    }
                };
                for channel in 0..3 {
                    vector[channel] += term.wb[0] * d_r[channel] + term.wb[1] * d_b[channel];
                }
            }
            let norm = vector[0] * vector[0] + vector[1] * vector[1] + vector[2] * vector[2];
            trace += weight * weight * term.eigenvalue * norm;
        }
    }
    Ok(Some(trace * model.crm.support.inflation(settings)))
}

pub(crate) fn value_weight(
    model: &ControlResponseModel,
    settings: &Settings,
    key: &looklab_schema::ControlKey,
    value: &ControlValue,
) -> f64 {
    model
        .value_weights(key, settings)
        .into_iter()
        .find(|(entry, _)| entry == value)
        .map(|(_, weight)| weight)
        .unwrap_or(0.0)
}

fn wb_derivatives(
    model: &MatchModel,
    realization: &realization::Realization,
    metric: ScoringMetric,
    xyz: Xyz,
) -> Option<([f64; 3], [f64; 3], [f64; 3])> {
    let step = 1e-4;
    let evaluate = |wb: [f64; 2], exposure: f64| {
        model.try_scored_ucs_shifted(metric, realization, xyz, wb, exposure)
    };
    let base = evaluate([0.0, 0.0], 0.0)?;
    let red = evaluate([step, 0.0], 0.0)?;
    let blue = evaluate([0.0, step], 0.0)?;
    let exposure = evaluate([0.0, 0.0], step)?;
    Some((
        [
            (red.j - base.j) / step,
            (red.a - base.a) / step,
            (red.b - base.b) / step,
        ],
        [
            (blue.j - base.j) / step,
            (blue.a - base.a) / step,
            (blue.b - base.b) / step,
        ],
        [
            (exposure.j - base.j) / step,
            (exposure.a - base.a) / step,
            (exposure.b - base.b) / step,
        ],
    ))
}
