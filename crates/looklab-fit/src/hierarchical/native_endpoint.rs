// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use looklab_model::clip::ClipSettings;

/// Saved native coordinates and the final conditional rendering clips.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeEndpoint {
    pub state: HierState,
    pub family_clips: Vec<NativeEndpointFamilyClip>,
    #[serde(default)]
    pub residual_masks: Vec<NativeEndpointResidualMask>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeEndpointFamilyClip {
    pub target: FamilyTargetId,
    pub clip: ClipSettings,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeEndpointResidualMask {
    pub target: FamilyTargetId,
    pub lambdas: StageLambdas,
    pub residual_free: Vec<bool>,
}

/// Certify a bound native endpoint without taking optimization steps.
pub fn certify_native_endpoint(
    input: &HierInput,
    options: &HierOptions,
    endpoint: &NativeEndpoint,
) -> Result<HierarchicalFit> {
    let mut bound_options = options.clone();
    bind_firmware_references(input, &mut bound_options)?;
    let options = &bound_options;
    validate_endpoint(input, options, endpoint)?;
    tracing::info!(
        families = endpoint.family_clips.len(),
        residual_masks = endpoint.residual_masks.len(),
        outer_iterations = endpoint.state.outer_iterations,
        "native endpoint certification started"
    );
    run_hierarchical(input, options, Some(endpoint))
}

fn validate_endpoint(
    input: &HierInput,
    options: &HierOptions,
    endpoint: &NativeEndpoint,
) -> Result<()> {
    validate(input)?;
    let state = &endpoint.state;
    if options.resume.is_some()
        || options.body_pin.fixed()
        || input
            .families
            .iter()
            .any(|family| matches!(family.mode, FamilyMode::Pinned(_)))
        || input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .any(|realization| {
                realization.model.is_some()
                    || realization
                        .images
                        .iter()
                        .any(|image| image.image.intent != ImageIntent::Native)
            })
    {
        return Err(FitError::Hierarchy("native endpoint requires free native-only input without response models or an optimization resume".to_string()));
    }
    if !(5..=HierStateGeneration::CURRENT.0).contains(&state.generation.0)
        || state.fingerprint != fingerprint_for_generation(input, options, state.generation)
    {
        return Err(FitError::ResumeMismatch);
    }
    let body_ids: BTreeSet<_> = input.bodies.iter().map(|body| &body.id).collect();
    let saved_bodies: BTreeSet<_> = state.bodies.iter().map(|body| &body.id).collect();
    if body_ids.len() != input.bodies.len()
        || saved_bodies.len() != state.bodies.len()
        || saved_bodies != body_ids
    {
        return Err(FitError::ResumeMismatch);
    }
    let groups = components(&input.bodies, &options.fit);
    let bindings = gauge_bindings(
        &input.bodies,
        &groups,
        &options.gauges,
        &options.gauge_scopes,
        &options.fit,
    )?;
    for binding in &bindings {
        let gauge = &binding.gauge;
        let saved = state
            .bodies
            .iter()
            .find(|body| body.id.as_str() == gauge.designated.as_str())
            .ok_or(FitError::ResumeMismatch)?;
        if saved
            .state
            .exposure
            .iter()
            .any(|offset| offset.mode == gauge.exposure_mode && offset.offset != 0.0)
            || saved
                .state
                .wb
                .iter()
                .any(|(mode, values)| *mode == gauge.wb_mode && *values != [0.0; 2])
        {
            return Err(FitError::ResumeMismatch);
        }
    }
    for saved in &state.bodies {
        let body = input
            .bodies
            .iter()
            .find(|body| body.id == saved.id)
            .ok_or(FitError::ResumeMismatch)?;
        let warm = &saved.state;
        Delta6::new(warm.delta.params()).map_err(|_| FitError::ResumeMismatch)?;
        let modes: BTreeSet<_> = body
            .realizations
            .iter()
            .flat_map(|realization| &realization.images)
            .map(|image| image.image.exposure_mode)
            .collect();
        let wb_modes: BTreeSet<_> = body
            .realizations
            .iter()
            .flat_map(|realization| &realization.images)
            .map(|image| image.wb_mode)
            .collect();
        let saved_modes: BTreeSet<_> = warm.exposure.iter().map(|offset| offset.mode).collect();
        let saved_wb: BTreeSet<_> = warm.wb.iter().map(|(mode, _)| *mode).collect();
        if saved_modes.len() != warm.exposure.len()
            || saved_wb.len() != warm.wb.len()
            || !modes.is_subset(&saved_modes)
            || !wb_modes.is_subset(&saved_wb)
            || saved_modes
                .iter()
                .any(|mode| !modes.contains(mode) && *mode != body.default_mode)
            || saved_wb
                .iter()
                .any(|mode| !wb_modes.contains(mode) && *mode != body.default_wb_mode)
            || warm
                .exposure
                .iter()
                .any(|offset| !offset.offset.is_finite())
            || warm
                .wb
                .iter()
                .any(|(_, values)| values.iter().any(|value| !value.is_finite()))
        {
            return Err(FitError::ResumeMismatch);
        }
    }
    let realizations: BTreeSet<_> = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .map(|realization| (&realization.id, &realization.target))
        .collect();
    let saved_realizations: BTreeSet<_> = state
        .realizations
        .iter()
        .map(|realization| (&realization.id, &realization.target))
        .collect();
    if realizations != saved_realizations || state.realizations.len() != realizations.len() {
        return Err(FitError::ResumeMismatch);
    }
    for saved in &state.realizations {
        let realization = input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .find(|realization| realization.id == saved.id && realization.target == saved.target)
            .ok_or(FitError::ResumeMismatch)?;
        let warm = &saved.state;
        if saved.recipe_fitted
            || warm.response.is_some()
            || !warm.coefficients.is_empty()
            || !(ClipSettings {
                k: warm.clip_k,
                ..ClipSettings::default_v1()
            })
            .validate()
            || !warm.damping.is_finite()
            || warm.damping < 0.0
            || warm.nuisances.len() != realization.images.len()
        {
            return Err(FitError::ResumeMismatch);
        }
        for (nuisance, image) in warm.nuisances.iter().zip(&realization.images) {
            if nuisance.exposure_mode != image.image.exposure_mode
                || nuisance.contributor != image.image.contributor
                || nuisance.weight.to_bits() != image.image.trust_weight.to_bits()
                || [nuisance.exposure, nuisance.wb_log_r, nuisance.wb_log_b]
                    .iter()
                    .any(|value| !value.is_finite())
            {
                return Err(FitError::ResumeMismatch);
            }
        }
    }
    let targets: BTreeSet<_> = input.families.iter().map(|family| &family.target).collect();
    let saved_targets: BTreeSet<_> = state.families.iter().map(|family| &family.target).collect();
    let clip_targets: BTreeSet<_> = endpoint
        .family_clips
        .iter()
        .map(|clip| &clip.target)
        .collect();
    if targets != saved_targets
        || state.families.len() != targets.len()
        || clip_targets != targets
        || endpoint.family_clips.len() != targets.len()
        || endpoint
            .family_clips
            .iter()
            .any(|clip| !clip.clip.validate())
    {
        return Err(FitError::ResumeMismatch);
    }
    if state.generation.0 == 5 || !endpoint.residual_masks.is_empty() {
        let mask_targets: BTreeSet<_> = endpoint
            .residual_masks
            .iter()
            .map(|mask| &mask.target)
            .collect();
        if mask_targets != targets
            || endpoint.residual_masks.len() != targets.len()
            || endpoint.residual_masks.iter().any(|mask| {
                if mask.residual_free.len() != looklab_model::basis::RESIDUAL_COEFS {
                    return true;
                }
                state
                    .families
                    .iter()
                    .find(|family| family.target == mask.target)
                    .is_none_or(|family| family.lambdas != mask.lambdas)
            })
        {
            return Err(FitError::ResumeMismatch);
        }
    }
    for family in &state.families {
        let lambdas = family.lambdas;
        if family.theta.iter().any(|value| !value.is_finite())
            || [
                lambdas.tone,
                lambdas.tint,
                lambdas.grl,
                lambdas.residual,
                lambdas.response_tone,
                lambdas.response_tint,
                lambdas.response_chroma,
                lambdas.response_hue,
                lambdas.response_lightness,
                lambdas.response_wb,
            ]
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
        {
            return Err(FitError::ResumeMismatch);
        }
    }
    let contributors = contributors_of(&input.bodies);
    if state.sigma.iter().map(|(id, _)| *id).collect::<Vec<_>>() != contributors
        || state
            .sigma
            .iter()
            .any(|(_, variance)| !variance.is_finite() || *variance <= 0.0)
    {
        return Err(FitError::ResumeMismatch);
    }
    let firmware_ids: BTreeSet<_> = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .flat_map(|realization| {
            realization.images.iter().map(|image| FamilyFirmwareId {
                family: realization.target.family.clone(),
                realization: realization.id.clone(),
                firmware: image.firmware.clone(),
            })
        })
        .collect();
    let saved_firmware: BTreeSet<_> = state.firmware.iter().map(|(id, _)| id.clone()).collect();
    if saved_firmware.len() != state.firmware.len()
        || saved_firmware != firmware_ids
        || state
            .firmware
            .iter()
            .any(|(_, values)| values.iter().any(|value| !value.is_finite()))
    {
        return Err(FitError::ResumeMismatch);
    }
    Ok(())
}
