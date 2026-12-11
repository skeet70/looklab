// SPDX-License-Identifier: AGPL-3.0-or-later
//! Exact candidate and body-state artifacts an assessment evaluates.

use std::collections::BTreeMap;

use looklab_body::InputTransform;
use looklab_fit::RgbSpace;
use looklab_model::file::LookDocument;
use looklab_model::realization::decode_crm;
use looklab_publish::RELEASE_ARTIFACT;
use looklab_schema::{
    ArtifactBinding, ArtifactRole, BodyRealizationVersionId, CaptureId, FirmwareId, FirmwareOffset,
    MatchParams, MatchParamsFormat, MatchRealizationParams, OutputEncoding,
};
use looklab_server::model_store::{self, StoredRealizationRevision};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::config::WorkerConfig;
use crate::db;
use crate::error::Result;
use crate::model_fit::RecipeLocalModes;
use crate::refit::{LOOK_ARTIFACT, ReleaseRecord};

use super::predict::{ExactModel, Nuisance};

pub(crate) struct LoadedRealization {
    pub revision: StoredRealizationRevision,
    pub transform: InputTransform,
    pub model: ExactModel,
    pub release: ReleaseRecord,
    pub output_encoding: OutputEncoding,
    capture_nuisances: BTreeMap<CaptureId, Nuisance>,
}

impl LoadedRealization {
    pub(crate) fn capture_nuisance(&self, id: CaptureId) -> Option<Nuisance> {
        self.capture_nuisances.get(&id).copied()
    }
}

#[derive(Deserialize)]
struct RevisionFitArtifact {
    state: RevisionCaptureState,
}

#[derive(Deserialize, Default)]
struct RevisionCaptureState {
    #[serde(default)]
    capture_nuisances: Vec<looklab_fit::RealizationCaptureNuisance>,
    #[serde(default)]
    recipe_local_modes: Option<RecipeLocalModes>,
}

pub(crate) async fn load_realization(
    pool: &SqlitePool,
    config: &WorkerConfig,
    candidate: &BodyRealizationVersionId,
) -> Result<LoadedRealization, String> {
    let id = looklab_schema::RealizationRevisionId::for_version(candidate);
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let revision = model_store::realization_revision(&mut conn, &id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("realization revision {} is not stored", id))?;
    if revision.subject != candidate.realization
        || revision.version != candidate.version
        || revision.target != candidate.target
    {
        return Err(format!(
            "realization revision {} does not name the candidate's subject and target",
            id
        ));
    }
    let state = model_store::body_state(
        &mut conn,
        &candidate.realization.body,
        revision.body_state_version,
    )
    .await
    .map_err(|error| error.to_string())?
    .ok_or_else(|| {
        format!(
            "body state {} is not stored",
            revision.body_state_version.get()
        )
    })?;
    drop(conn);

    let transform: InputTransform = serde_json::from_slice(&read_binding(
        config,
        &state.pins.input_transform,
        ArtifactRole::InputTransform,
    )?)
    .map_err(|error| format!("input transform is not valid JSON: {error}"))?;
    if transform.body().as_str() != candidate.realization.body.as_str() {
        return Err("input transform names another body".to_owned());
    }
    let mut params: MatchParams = serde_json::from_slice(&read_binding(
        config,
        &state.pins.body_params,
        ArtifactRole::BodyRealizationParams,
    )?)
    .map_err(|error| format!("body realization params are not valid JSON: {error}"))?;
    let capture_state = match revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::FitResume)
    {
        Some(binding) => {
            serde_json::from_slice::<RevisionFitArtifact>(&read_binding(
                config,
                binding,
                ArtifactRole::FitResume,
            )?)
            .map_err(|error| format!("realization fit artifact is not valid JSON: {error}"))?
            .state
        }
        None => RevisionCaptureState::default(),
    };
    let mut capture_nuisances = BTreeMap::new();
    for capture in capture_state.capture_nuisances {
        let nuisance = Nuisance {
            exposure: capture.exposure,
            wb_r: capture.wb_log_r,
            wb_b: capture.wb_log_b,
        };
        if ![nuisance.exposure, nuisance.wb_r, nuisance.wb_b]
            .into_iter()
            .all(f64::is_finite)
            || capture_nuisances.insert(capture.id, nuisance).is_some()
        {
            return Err("realization capture nuisance is nonfinite or duplicated".to_owned());
        }
    }
    if let Some(local) = capture_state.recipe_local_modes {
        params.exposure.extend(local.exposure);
        params.wb.extend(local.wb);
    }
    params
        .validate(&candidate.realization.body)
        .map_err(|error| format!("body realization params are invalid: {error}"))?;

    let look_bytes = match revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::Look)
    {
        Some(binding) => read_binding(config, binding, ArtifactRole::Look)?,
        None => read_target_artifact(config, pool, &candidate.target, LOOK_ARTIFACT).await?,
    };
    let look = LookDocument::decode(&look_bytes)
        .map_err(|error| format!("realization Look does not decode: {error}"))?
        .layers
        .ok_or_else(|| "realization Look has no layers".to_owned())?;
    let crm = match revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::ControlResponse)
    {
        Some(binding) => Some(
            decode_crm(&read_binding(
                config,
                binding,
                ArtifactRole::ControlResponse,
            )?)
            .map_err(|error| format!("control response does not decode: {error}"))?,
        ),
        None => None,
    };
    let crm_version = crm.as_ref().map_or(0, |crm| crm.version);
    if revision.control_response_version != crm_version {
        return Err("control response does not bind the candidate revision".to_owned());
    }
    let realization_params: MatchRealizationParams = match revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::RealizationParams)
    {
        Some(binding) => serde_json::from_slice(&read_binding(
            config,
            binding,
            ArtifactRole::RealizationParams,
        )?)
        .map_err(|error| format!("realization params are not valid JSON: {error}"))?,
        None if crm.is_none() => reference_params(pool, config, candidate, &revision).await?,
        None => return Err("realization revision has no realization-params artifact".to_owned()),
    };
    if crm.is_some() {
        realization_params.validate()
    } else {
        realization_params.validate_native()
    }
    .map_err(|error| format!("realization params are invalid: {error}"))?;
    if realization_params.realization != *candidate
        || realization_params.family != candidate.target
        || realization_params.version != candidate.version.get()
        || realization_params.control_response_version != crm_version
        || (realization_params.clip_k - revision.clip_k).abs() > 1e-12
    {
        return Err("realization params do not bind the candidate revision".to_owned());
    }
    let release_bytes =
        read_target_artifact(config, pool, &candidate.target, RELEASE_ARTIFACT).await?;
    let release: ReleaseRecord = serde_json::from_slice(&release_bytes)
        .map_err(|error| format!("target release record is not valid JSON: {error}"))?;
    if release.version != candidate.target.version.get() {
        return Err("target release record names another version".to_owned());
    }
    let output_encoding = output_encoding(release.output_space);
    let model = ExactModel::new(
        look,
        crm,
        params,
        realization_params.clone(),
        revision.clip_k,
        release.output_space,
        revision.input_transform_version,
        revision.realization_params_version,
    )?;
    Ok(LoadedRealization {
        revision,
        transform,
        model,
        release,
        output_encoding,
        capture_nuisances,
    })
}

async fn reference_params(
    pool: &SqlitePool,
    config: &WorkerConfig,
    candidate: &BodyRealizationVersionId,
    revision: &StoredRealizationRevision,
) -> Result<MatchRealizationParams, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let artifacts = model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
        .await
        .map_err(|error| error.to_string())?;
    drop(conn);
    if artifacts
        .iter()
        .any(|artifact| artifact.role == ArtifactRole::NativeWarmState)
    {
        return Err("native realization revision has no realization-params artifact".to_owned());
    }
    // Recipe-stage revisions without a CRM store firmware offsets only in the private fit.
    let fit = artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::FitResume)
        .ok_or_else(|| "reference realization has no fit artifact".to_owned())?;
    let bytes = read_binding(config, fit, ArtifactRole::FitResume)?;
    let (firmware, firmware_binding) =
        crate::model_fit::decode_fit_firmware(&bytes, &candidate.realization, &candidate.target)
            .map_err(|error| format!("reference realization firmware does not decode: {error}"))?;
    let firmware = firmware
        .into_iter()
        .map(|(id, [t_shift, log_g_shift])| FirmwareOffset {
            firmware: FirmwareId {
                body: id.body,
                epoch: id.epoch,
                version: id.version,
            },
            t_shift,
            log_g_shift,
            state: None,
        })
        .collect();
    Ok(MatchRealizationParams {
        format: MatchParamsFormat::V1,
        realization: candidate.clone(),
        family: candidate.target.clone(),
        version: candidate.version.get(),
        control_response_version: 0,
        clip_k: revision.clip_k,
        firmware,
        firmware_not_estimated: Vec::new(),
        firmware_binding,
    })
}

pub(crate) async fn read_target_artifact(
    config: &WorkerConfig,
    pool: &SqlitePool,
    target: &looklab_schema::FamilyTargetId,
    name: &str,
) -> Result<Vec<u8>, String> {
    let artifacts = db::manifest_artifacts(pool, target.family.as_str(), target.version.get())
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("target {} has no manifest", target.to_key()))?;
    let artifact = artifacts
        .iter()
        .find(|artifact| artifact.name == name)
        .ok_or_else(|| format!("target {} has no `{name}` artifact", target.to_key()))?;
    let path = config.blobs.join(&artifact.sha256);
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if db::hex(&Sha256::digest(&bytes)) != artifact.sha256 {
        return Err(format!(
            "target {name} bytes differ from their immutable hash"
        ));
    }
    Ok(bytes)
}

pub(crate) fn read_binding(
    config: &WorkerConfig,
    binding: &ArtifactBinding,
    role: ArtifactRole,
) -> Result<Vec<u8>, String> {
    if binding.role != role {
        return Err("artifact role differs from its pinned role".to_owned());
    }
    let path = config.blobs.join(binding.sha256.to_hex());
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("{} {}: {error}", role.as_str(), binding.sha256.to_hex()))?;
    if looklab_schema::Sha256Hex::from_bytes(Sha256::digest(&bytes).into()) != binding.sha256 {
        return Err(format!(
            "{} bytes differ from their immutable hash",
            role.as_str()
        ));
    }
    Ok(bytes)
}

pub(crate) struct FitMembershipEvidence {
    pub membership: model_store::EvidenceMembership,
    pub fit_rows: std::collections::BTreeSet<looklab_schema::ImageRef>,
}

pub(crate) async fn private_membership(
    pool: &SqlitePool,
    config: &WorkerConfig,
    revision: &StoredRealizationRevision,
) -> Result<Option<FitMembershipEvidence>, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let artifacts = model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
        .await
        .map_err(|error| error.to_string())?;
    drop(conn);
    let Some(binding) = artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::EvidenceMembership)
    else {
        return Ok(None);
    };
    use sha2::{Digest, Sha256};
    let verified = |binding: &ArtifactBinding| -> Result<Vec<u8>, String> {
        let bytes = read_binding(config, binding, binding.role)?;
        if looklab_schema::Sha256Hex::from_bytes(Sha256::digest(&bytes).into()) != binding.sha256 {
            return Err("fit membership artifact hash does not match its immutable pin".to_owned());
        }
        Ok(bytes)
    };
    let membership: model_store::EvidenceMembership =
        serde_json::from_slice(&verified(binding)?)
            .map_err(|error| format!("evidence membership does not decode: {error}"))?;
    // The fit resume was serialized from the same pre-persist membership. A
    // standalone report inventory is not proof of the candidate's fit split.
    let fit = artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::FitResume)
        .ok_or_else(|| "missing fit resume membership pin".to_owned())?;
    #[derive(Deserialize)]
    struct FitMembership {
        membership: model_store::EvidenceMembership,
        state: FitMembershipState,
    }
    #[derive(Deserialize)]
    struct FitMembershipState {
        fit_rows: Vec<looklab_schema::ImageRef>,
    }
    let fit: FitMembership = serde_json::from_slice(&verified(fit)?)
        .map_err(|error| format!("fit resume membership does not decode: {error}"))?;
    if fit.membership != membership {
        return Err("fit resume and private membership inventories disagree".to_owned());
    }
    let fit_rows: std::collections::BTreeSet<_> = fit.state.fit_rows.iter().cloned().collect();
    if fit_rows.is_empty()
        || fit_rows.len() != fit.state.fit_rows.len()
        || fit_rows.iter().any(|image| {
            !membership.blobs.iter().any(|blob| {
                &blob.image == image && blob.role == model_store::EvidenceRole::Training
            })
        })
    {
        return Err(
            "fit row inventory is empty, duplicated or inconsistent with membership".to_owned(),
        );
    }
    Ok(Some(FitMembershipEvidence {
        membership,
        fit_rows,
    }))
}

pub(crate) fn output_encoding(space: RgbSpace) -> OutputEncoding {
    match space {
        RgbSpace::Srgb => OutputEncoding::Srgb,
        RgbSpace::AdobeRgb => OutputEncoding::AdobeRgb,
        RgbSpace::Rec2020 => OutputEncoding::Rec2020,
        RgbSpace::DisplayP3 => OutputEncoding::DisplayP3,
        RgbSpace::ProPhoto => OutputEncoding::ProPhoto,
    }
}

/// The native-stage marker is written only for native revisions.
pub(crate) async fn is_native_revision(
    conn: &mut sqlx::SqliteConnection,
    revision: &StoredRealizationRevision,
) -> Result<bool, String> {
    let artifacts = model_store::artifacts(conn, "realization_revision", revision.id.as_str())
        .await
        .map_err(|error| error.to_string())?;
    Ok(artifacts
        .iter()
        .any(|artifact| artifact.role == ArtifactRole::NativeWarmState))
}
