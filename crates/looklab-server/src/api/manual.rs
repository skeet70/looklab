// SPDX-License-Identifier: AGPL-3.0-or-later

use std::str::FromStr;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use looklab_schema::{
    CapabilityKey, ManualConfirmationSubmission, ManualSubmissionReceipt, ManualUrl,
    ModeratorEvidence, ModeratorEvidenceKind, ModeratorFirmwareScope, ModeratorRecord, Sha256Hex,
};
use looklab_upload::{
    AttestationHash, Challenge, ManualConfirmationRequest, ManualModeration,
    ManualWithdrawalRequest, RequestDomain, SendManifest, SessionSignature,
    canonical_send_manifest_bytes, request_digest, send_manifest_hash,
};
use serde::Deserialize;

use crate::api::auth::{self, SessionAuth};
use crate::api::{authorize_digest, decode_nonce};
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::manual_confirm;
use crate::rate_limit::{Action, RateKey};
use crate::state::AppState;
use crate::store::{self, NewSend};

const MAX_MODERATOR_DESCRIPTION: usize = 2000;

fn camera_id_from_path(make: &str, model: &str) -> ApiResult<looklab_schema::BodyId> {
    looklab_schema::BodyId::try_from(format!("{make}/{model}"))
        .map_err(|_| ApiError::new(ErrorCode::NotFound))
}

pub async fn page(
    State(state): State<Arc<AppState>>,
    Path((make, model)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !state.rate_limiter.check(&RateKey::PublicRead) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    let camera_id = camera_id_from_path(&make, &model)?;
    let Some(camera) = state.manuals.camera(&camera_id) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let summary = manual_confirm::summary(&state.db, camera)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let page = looklab_publish::ManualPage::from_camera(
        camera,
        state.manuals.catalog().catalog_version,
        state.manuals.digest(),
        looklab_publish::PreparationPage::default(),
        summary,
    );
    Ok(Json(page).into_response())
}

pub async fn summary(
    State(state): State<Arc<AppState>>,
    Path((make, model)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !state.rate_limiter.check(&RateKey::PublicRead) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    let camera_id = camera_id_from_path(&make, &model)?;
    let Some(camera) = state.manuals.camera(&camera_id) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let summary = manual_confirm::summary(&state.db, camera)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    Ok(Json(summary).into_response())
}

pub async fn confirm(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    body: Bytes,
) -> ApiResult<Response> {
    let request: ManualConfirmationRequest =
        serde_json::from_slice(&body).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    if request.canonical_bytes().as_slice() != body.as_ref() {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    request
        .confirmation
        .validate_structure()
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    request
        .confirmation
        .validate(state.manuals.catalog())
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    let Some(camera) = state.manuals.camera(&request.confirmation.camera) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let nonce = decode_nonce(&request.nonce)?;

    let manifest_bytes = URL_SAFE_NO_PAD
        .decode(&request.send_manifest)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    if manifest_bytes.len() > state.config.limits.max_manifest_bytes {
        return Err(ApiError::new(ErrorCode::SendManifestInvalid));
    }
    let (send_manifest, rest) = postcard::take_from_bytes::<SendManifest>(&manifest_bytes)
        .map_err(|_| ApiError::new(ErrorCode::SendManifestInvalid))?;
    if !rest.is_empty() || canonical_send_manifest_bytes(&send_manifest) != manifest_bytes {
        return Err(ApiError::new(ErrorCode::SendManifestInvalid));
    }
    send_manifest
        .validate(
            state.config.limits.max_batches,
            state.config.limits.max_attestations,
        )
        .map_err(|_| ApiError::new(ErrorCode::SendManifestInvalid))?;
    let manifest_hash = send_manifest_hash(&send_manifest);

    let digest = request.confirmation.digest();
    let attestation = AttestationHash::from_bytes(*digest.as_bytes());
    if !send_manifest.contains_attestation(&attestation) {
        return Err(ApiError::new(ErrorCode::SendManifestInvalid));
    }

    if !state.rate_limiter.check(&RateKey::GlobalSigned) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }

    let challenge = Challenge::for_send(&nonce, &manifest_hash);
    let actor = session
        .authorize(challenge.as_bytes(), &request.session_signature)
        .await?;
    let credential = actor.credential().clone();
    if !state.rate_limiter.check(&RateKey::Action {
        action: Action::Confirmation,
        credential: credential.clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }

    match store::find_send(&state.db, &nonce)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
    {
        Some(send) => {
            crate::api::upload::check_send_binding(&send, manifest_hash.as_bytes(), &credential)?;
            crate::api::upload::check_send_open(&send)?;
        }
        None => {
            let batch_hashes = send_manifest
                .batches
                .iter()
                .map(|hash| *hash.as_bytes())
                .collect::<Vec<_>>();
            let attestation_hashes = send_manifest
                .attestations
                .iter()
                .map(|hash| *hash.as_bytes())
                .collect::<Vec<_>>();
            let new_send = NewSend {
                manifest_hash: manifest_hash.as_bytes(),
                nonce: &nonce,
                credential_id: credential.as_str().as_bytes(),
                token_hash: session.token_hash().as_bytes(),
                batch_hashes: &batch_hashes,
                attestation_hashes: &attestation_hashes,
            };
            match store::establish_send(&state.db, &new_send)
                .await
                .map_err(|_| ApiError::new(ErrorCode::Internal))?
            {
                store::EstablishSend::Established => {}
                store::EstablishSend::Existing(send) => {
                    crate::api::upload::check_send_binding(
                        &send,
                        manifest_hash.as_bytes(),
                        &credential,
                    )?;
                    crate::api::upload::check_send_open(&send)?;
                }
                store::EstablishSend::Unknown => {
                    return Err(ApiError::new(ErrorCode::NonceUnknown));
                }
                store::EstablishSend::Expired => {
                    return Err(ApiError::new(ErrorCode::NonceExpired));
                }
                store::EstablishSend::Replayed => {
                    return Err(ApiError::new(ErrorCode::NonceReplayed));
                }
            }
        }
    }
    match store::find_send_attestation(&state.db, &nonce, digest.as_bytes())
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
    {
        None => return Err(ApiError::new(ErrorCode::SendManifestInvalid)),
        Some(Some(_)) => return Err(ApiError::new(ErrorCode::Conflict)),
        Some(None) => {}
    }

    match manual_confirm::record(
        &state.db,
        &credential,
        camera,
        &request.confirmation,
        digest,
        session.token_hash().as_bytes(),
        &nonce,
    )
    .await
    {
        Ok(_) => {}
        Err(manual_confirm::RecordError::AttestationNotPending)
        | Err(manual_confirm::RecordError::Blocked) => {
            return Err(ApiError::new(ErrorCode::Conflict));
        }
        Err(manual_confirm::RecordError::CredentialBlocked) => {
            return Err(ApiError::new(ErrorCode::CredentialBlocked));
        }
        Err(manual_confirm::RecordError::Database(_)) => {
            return Err(ApiError::new(ErrorCode::Internal));
        }
    }
    let summary = manual_confirm::summary(&state.db, camera)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let receipt = ManualSubmissionReceipt {
        camera: camera.id.clone(),
        owner_linkage: manual_confirm::owner_linkage(&state.db, &camera.id, &credential)
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?,
        recorded_checks: u32::try_from(request.confirmation.observations.len()).unwrap_or(u32::MAX),
    };
    Ok(Json(ManualConfirmationSubmission { summary, receipt }).into_response())
}

pub async fn withdraw_confirmation(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    body: Bytes,
) -> ApiResult<Response> {
    let request: ManualWithdrawalRequest =
        serde_json::from_slice(&body).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    if request.canonical_bytes().as_slice() != body.as_ref() {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let Some(camera) = state.manuals.camera(&request.camera) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let digest = request_digest(
        RequestDomain::WithdrawManualConfirmation,
        request.camera.as_str().as_bytes(),
    );
    let actor = authorize_digest(
        &state,
        &session,
        &request.nonce,
        &request.session_signature,
        &digest,
    )
    .await?;
    if !state.rate_limiter.check(&RateKey::Action {
        action: Action::Withdraw,
        credential: actor.credential().clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    manual_confirm::withdraw(&state.db, actor.credential(), camera)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModerateRequest {
    pub nonce: String,
    pub session_signature: SessionSignature,
    pub definition_digest: Sha256Hex,
    pub confirmed: bool,
    pub evidence: ModeratorEvidenceRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeratorEvidenceRequest {
    pub kind: ModeratorEvidenceKind,
    #[serde(default)]
    pub url: Option<String>,
    pub description: String,
    pub firmware_scope: ModeratorFirmwareScope,
}

pub async fn moderate(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    Path((make, model, key)): Path<(String, String, String)>,
    payload: Result<Json<ModerateRequest>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Response> {
    let Json(request) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let camera_id = camera_id_from_path(&make, &model)?;
    let Some(camera) = state.manuals.camera(&camera_id) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let Ok(key) = CapabilityKey::from_str(&key) else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let Some(capability) = camera
        .capabilities
        .iter()
        .find(|capability| capability.key == key)
    else {
        return Err(ApiError::new(ErrorCode::NotFound));
    };
    let definition_digest = capability.definition_digest(camera);
    if request.definition_digest != definition_digest {
        return Err(ApiError::new(ErrorCode::Conflict));
    }
    let description = request.evidence.description.trim();
    if description.is_empty()
        || description.chars().count() > MAX_MODERATOR_DESCRIPTION
        || description.chars().any(char::is_control)
    {
        return Err(ApiError::new(ErrorCode::SchemaInvalid));
    }
    let url = request
        .evidence
        .url
        .as_deref()
        .map(ManualUrl::new)
        .transpose()
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    if request.evidence.kind == ModeratorEvidenceKind::Video && url.is_none() {
        return Err(ApiError::new(ErrorCode::SchemaInvalid));
    }
    let evidence = ModeratorEvidence {
        kind: request.evidence.kind,
        url,
        description: description.to_owned(),
        firmware_scope: request.evidence.firmware_scope,
    };
    let moderation = ManualModeration {
        camera: camera.id.clone(),
        key,
        definition_digest,
        confirmed: request.confirmed,
        evidence: evidence.clone(),
    };
    let digest = request_digest(
        RequestDomain::ModerateManualConfirmation,
        &moderation.canonical_bytes(),
    );
    let actor = authorize_digest(
        &state,
        &session,
        &request.nonce,
        &request.session_signature,
        &digest,
    )
    .await?;
    auth::require_moderator(&state, &actor).await?;
    if !state.rate_limiter.check(&RateKey::Action {
        action: Action::Confirmation,
        credential: actor.credential().clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    let record = ModeratorRecord {
        confirmed: request.confirmed,
        evidence,
    };
    manual_confirm::record_moderator(
        &state.db,
        camera,
        key,
        &definition_digest,
        actor.credential(),
        &record,
    )
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let summary = manual_confirm::summary(&state.db, camera)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    Ok(Json(summary).into_response())
}
