// SPDX-License-Identifier: AGPL-3.0-or-later
//! Executes observed-JPEG controls and settings recovery on exact candidate evidence.

use std::collections::{BTreeMap, BTreeSet};

use looklab_color::ucs::{Ucs, delta_e_ucs};
use looklab_model::realization::{ControlValue, Settings};
use looklab_schema::{ControlKey, ControlType, Epoch};

use crate::assessment::{
    AssessmentBinding, ControlClaim, ControlsAssessmentInput, EvidenceSource, ObservedJpeg,
    ProtocolAssessment, RecoveryObservation, SettingObservation, assess_controls, default_value,
    median,
};
use crate::model_assessment::artifacts::LoadedRealization;
use crate::model_assessment::evidence::{self, Evidence};
use crate::model_assessment::predict::{ExactModel, Nuisance, observed_ucs, output_space};

pub(crate) fn run(
    mut binding: AssessmentBinding,
    loaded: &LoadedRealization,
    evidence: &Evidence,
    max_samples_per_image: usize,
) -> Result<(ProtocolAssessment, Vec<usize>), String> {
    let controls_fitted = loaded.model.has_control_response();
    let epoch_id = loaded.revision.subject.epoch.get();
    let epoch = evidence
        .pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == epoch_id)
        .ok_or_else(|| format!("epoch {epoch_id} is not declared"))?;
    let space = loaded.model.space();
    let mut training = Vec::new();
    let mut held_out = Vec::new();
    let mut recoveries = Vec::new();
    let mut claims: BTreeMap<(ControlKey, ControlValue), ControlClaim> = BTreeMap::new();
    let mut assessed = Vec::new();
    let mut cells = BTreeSet::new();
    let mut evaluated = BTreeSet::new();
    let default_settings = controls_fitted.then(|| default_settings(epoch));
    for image in &evidence.images {
        let pool_image = &evidence.pool.images[image.pool_index];
        if output_space(pool_image.samples.header().output_space) != space {
            continue;
        }
        if !controls_fitted
            && !crate::pool::defaults_match(epoch, &loaded.revision.target.family, &image.settings)
        {
            continue;
        }
        // Do not hide a training/assessment overlap from the protocol.
        if evidence.training_groups.contains(&image.group) {
            training.push(SettingObservation {
                group: image.group.clone(),
                settings: image.settings.clone(),
                firmware: Some(image.context.firmware.clone()),
                wb_mode: Some(image.context.wb_mode.clone()),
                source: EvidenceSource::Observed,
            });
        }
        if !evidence.assessment_groups.contains(&image.group) {
            continue;
        }
        assessed.push(image.point());
        let transform = pool_image
            .transform
            .mul(&loaded.transform.delta().transform());
        let admitted_count = pool_image
            .admitted
            .iter()
            .filter(|admitted| **admitted)
            .count();
        let stride = admitted_count.div_ceil(max_samples_per_image.max(1)).max(1);
        let sample_indices: Vec<_> = pool_image
            .admitted
            .iter()
            .enumerate()
            .filter_map(|(index, admitted)| (*admitted).then_some(index))
            .step_by(stride)
            .collect();
        let recovery_defaults = default_settings
            .as_ref()
            .filter(|settings| image.settings != **settings && recoveries.len() < 8);
        let start = held_out.len();
        if let Some(recovery) = score_capture(
            &loaded.model,
            &evidence.pool.resources.schema,
            epoch,
            image,
            transform,
            &pool_image.samples,
            &sample_indices,
            recovery_defaults,
            &mut held_out,
        )? {
            recoveries.push(recovery);
        }
        if held_out.len() > start {
            evaluated.insert(image.pool_index);
            cells.extend(held_out[start..].iter().map(|row| row.cell.clone()));
        }
        if controls_fitted {
            collect_claims(epoch, image, &mut claims);
        }
    }
    if assessed.is_empty() {
        assessed.push(looklab_schema::AssessedPoint {
            settings: crate::assessment::setting_combination(&Settings::new(), epoch),
            firmware: None,
            wb_mode: None,
        });
    }
    assessed.sort();
    assessed.dedup();
    binding.scope.points = assessed;
    binding.scope.defaults_assessed = !controls_fitted
        || binding
            .scope
            .points
            .iter()
            .any(|point| point.settings.is_empty());
    binding.scope.colour_cells = cells.iter().cloned().collect();
    binding.scope.exposure_cells = Vec::new();
    Ok((
        assess_controls(ControlsAssessmentInput {
            binding,
            schema: evidence.pool.resources.schema.clone(),
            epoch: epoch_id,
            pinned: evidence::pinned_modes(evidence),
            training,
            held_out,
            recoveries,
            claims: claims.into_values().collect(),
        }),
        evaluated.into_iter().collect(),
    ))
}

/// Predict with the pinned body/realization only. Ordinary matching has no
/// capture-specific JPEG from which to estimate exposure or WB corrections.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit pinned inputs and output rows"
)]
fn score_capture(
    model: &ExactModel,
    schema: &looklab_schema::ControlSchema,
    epoch: &Epoch,
    image: &evidence::EvidenceImage,
    transform: looklab_color::Mat3,
    samples: &looklab_samples::SampleSet,
    probe: &[usize],
    recovery_defaults: Option<&Settings>,
    held_out: &mut Vec<ObservedJpeg>,
) -> Result<Option<RecoveryObservation>, String> {
    let space = model.space();
    let exposure_mode = crate::pool::exposure_mode_key(schema, epoch.id, &image.settings)
        .map_err(|error| error.to_string())?;
    let realization = model.realize(
        &image.settings,
        &image.context.firmware,
        &image.context.wb_mode,
        &exposure_mode,
    )?;
    let mut true_errors = Vec::new();
    let mut observed_samples = Vec::new();
    for &index in probe {
        let (predicted, input) = model.predict_camera(
            &realization,
            transform,
            samples.in_rgb()[index].map(f64::from),
            Nuisance::default(),
        );
        let observed = observed_ucs(samples, index, space);
        // Use the same input-only probe indices for every candidate in the
        // recovery search, regardless of the true setting's realized cells.
        if recovery_defaults.is_some() {
            observed_samples.push(observed);
            true_errors.push(delta_e_ucs(predicted, observed));
        }
        if let Some(cell) = evidence::cell_for_scene(input.xyz) {
            held_out.push(ObservedJpeg {
                group: image.group.clone(),
                settings: image.settings.clone(),
                firmware: Some(image.context.firmware.clone()),
                wb_mode: Some(image.context.wb_mode.clone()),
                cell,
                predicted,
                observed,
                source: EvidenceSource::Observed,
            });
        }
    }
    let Some(defaults) = recovery_defaults.filter(|_| !probe.is_empty()) else {
        return Ok(None);
    };
    let recovered = recover_settings(
        model,
        &image.context.firmware,
        &image.context.wb_mode,
        transform,
        samples,
        probe,
        &observed_samples,
        schema,
        epoch,
        defaults,
    )?;
    let recovered_exposure = crate::pool::exposure_mode_key(schema, epoch.id, &recovered)
        .map_err(|error| error.to_string())?;
    let recovered_realization = model.realize(
        &recovered,
        &image.context.firmware,
        &image.context.wb_mode,
        &recovered_exposure,
    )?;
    let recovered_errors: Vec<f64> = probe
        .iter()
        .zip(&observed_samples)
        .map(|(&index, observed)| {
            let (predicted, _) = model.predict_camera(
                &recovered_realization,
                transform,
                samples.in_rgb()[index].map(f64::from),
                Nuisance::default(),
            );
            delta_e_ucs(predicted, *observed)
        })
        .collect();
    Ok(Some(RecoveryObservation {
        group: image.group.clone(),
        true_settings: image.settings.clone(),
        recovered_settings: recovered,
        firmware: Some(image.context.firmware.clone()),
        wb_mode: Some(image.context.wb_mode.clone()),
        true_median_de: median(&true_errors).ok_or("nonfinite true-setting recovery error")?,
        recovered_median_de: median(&recovered_errors)
            .ok_or("nonfinite recovered-setting error")?,
        source: EvidenceSource::Observed,
    }))
}

fn collect_claims(
    epoch: &Epoch,
    image: &crate::model_assessment::evidence::EvidenceImage,
    claims: &mut BTreeMap<(ControlKey, ControlValue), ControlClaim>,
) {
    for control in &epoch.controls {
        if !control.look_affecting {
            continue;
        }
        let Some(value) = image.settings.get(&control.key) else {
            continue;
        };
        if *value == default_value(control) {
            continue;
        }
        let isolated = epoch.controls.iter().all(|other| {
            if !other.look_affecting || other.key == control.key {
                return true;
            }
            image.settings.get(&other.key) == Some(&default_value(other))
        });
        if !isolated {
            continue;
        }
        claims
            .entry((control.key.clone(), value.clone()))
            .or_insert_with(|| ControlClaim {
                key: control.key.clone(),
                values: vec![value.clone()],
                interval: None,
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn recover_settings(
    model: &ExactModel,
    firmware: &looklab_schema::FirmwareId,
    wb_mode: &looklab_schema::WbModeKey,
    transform: looklab_color::Mat3,
    samples: &looklab_samples::SampleSet,
    probe: &[usize],
    observed: &[Ucs],
    schema: &looklab_schema::ControlSchema,
    epoch: &Epoch,
    default_settings: &Settings,
) -> Result<Settings, String> {
    let mut settings = default_settings.clone();
    for _ in 0..2 {
        for control in &epoch.controls {
            if !control.look_affecting {
                continue;
            }
            let candidates = candidate_values(control);
            let mut best = settings.get(&control.key).cloned();
            let mut best_cost = f64::INFINITY;
            for value in candidates {
                let mut trial = settings.clone();
                trial.set(control.key.clone(), value.clone());
                let exposure_mode = crate::pool::exposure_mode_key(schema, epoch.id, &trial)
                    .map_err(|error| error.to_string())?;
                let realization = model.realize(&trial, firmware, wb_mode, &exposure_mode)?;
                let errors: Vec<f64> = probe
                    .iter()
                    .zip(observed)
                    .map(|(index, target)| {
                        let (predicted, _) = model.predict_camera(
                            &realization,
                            transform,
                            samples.in_rgb()[*index].map(f64::from),
                            Nuisance::default(),
                        );
                        delta_e_ucs(predicted, *target)
                    })
                    .collect();
                let cost = median(&errors).unwrap_or(f64::INFINITY);
                if cost < best_cost {
                    best_cost = cost;
                    best = Some(value);
                }
            }
            if let Some(value) = best {
                settings.set(control.key.clone(), value);
            }
        }
    }
    Ok(settings)
}

fn candidate_values(control: &looklab_schema::Control) -> Vec<ControlValue> {
    match control.kind {
        ControlType::Int | ControlType::Decimal => {
            let steps: Vec<ControlValue> = control
                .steps()
                .into_iter()
                .map(ControlValue::Step)
                .collect();
            if steps.len() <= 9 {
                return steps;
            }
            let stride = steps.len().div_ceil(9);
            steps.into_iter().step_by(stride).collect()
        }
        ControlType::Enum => control
            .values
            .as_ref()
            .map(|values| values.iter().cloned().map(ControlValue::Enum).collect())
            .unwrap_or_default(),
        ControlType::Bool => vec![ControlValue::Bool(false), ControlValue::Bool(true)],
    }
}

fn default_settings(epoch: &Epoch) -> Settings {
    let mut settings = Settings::new();
    for control in &epoch.controls {
        if control.look_affecting {
            settings.set(control.key.clone(), default_value(control));
        }
    }
    settings
}

#[cfg(test)]
mod prediction_conditioning;
