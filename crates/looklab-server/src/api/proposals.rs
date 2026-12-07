// SPDX-License-Identifier: AGPL-3.0-or-later
//! Proposal submission, confirmations, discussion and the fixture export.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::Path;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::http::header;
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use looklab_schema::{
    FixtureDonation, FixtureUpload, LabeledTag, ProposalKind, ProposalSigningBody, Sha256Hex,
    split_fixture_upload,
};
use looklab_upload::{
    Challenge, POW_K, PowSolutions, RequestDomain, SessionSignature, request_digest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::auth::{self, SessionAuth};
use crate::api::{authorize_bodyless, authorize_bound, authorize_digest, decode_nonce};
use crate::blob::BlobHash;
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{BlobAttemptId, ProposalId};
use crate::proposals::{
    MessageAuthor, ModProposal, ProposalError, ProposalMessage, SnapshotRecord, Submission,
};
use crate::rate_limit::Action;
use crate::state::AppState;
use crate::trust::CredentialStanding;

impl From<ProposalError> for ApiError {
    fn from(error: ProposalError) -> Self {
        let code = match error {
            ProposalError::Database(_) | ProposalError::Corrupt | ProposalError::Storage(_) => {
                ErrorCode::Internal
            }
            ProposalError::Admin(admin) => return admin.into(),
            ProposalError::InvalidPayload(_) | ProposalError::InvalidFixture(_) => {
                ErrorCode::SchemaInvalid
            }
            ProposalError::UnknownProposal => ErrorCode::NotFound,
            ProposalError::Blocked => ErrorCode::CredentialBlocked,
            ProposalError::Closed => ErrorCode::Conflict,
            // The nonce is spent by now; a 408 makes HTTP/1.1 clients resend the request.
            ProposalError::RoundTripTimeout => ErrorCode::SimulationTimeout,
            ProposalError::RoundTrip(_) | ProposalError::Snapshot(_) => ErrorCode::SchemaInvalid,
        };
        Self::new(code)
    }
}

/// The JSON header of a proposal submission.
#[derive(Deserialize)]
pub struct SubmitRequest {
    kind: String,
    payload: String,
    #[serde(default)]
    fixtures: Vec<FixtureDonation>,
    pow: Vec<u64>,
    nonce: String,
    session_signature: SessionSignature,
}

pub async fn submit(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<SubmitRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let kind = payload
        .kind
        .parse::<ProposalKind>()
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    let bytes = signing_bytes(&ProposalSigningBody {
        kind,
        payload: &payload.payload,
        fixtures: &payload.fixtures,
    })?;
    let digest = request_digest(RequestDomain::Proposal, &bytes);
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Proposal,
        &digest,
    )
    .await?;
    if !kind.publicly_submittable() {
        if kind != ProposalKind::GateOverride {
            return Err(ApiError::new(ErrorCode::Forbidden));
        }
        auth::require_moderator(&state, &actor).await?;
    }
    let credential = actor.credential().clone();
    let challenge = Challenge::new(&decode_nonce(&payload.nonce)?, &digest);
    verify_pow(&state, &credential, challenge, &payload.pow).await?;
    let submitted = crate::proposals::submit(
        &state,
        &credential,
        Submission {
            kind,
            payload: payload.payload,
            fixtures: payload.fixtures,
            lut: None,
        },
    )
    .await?;
    Ok((axum::http::StatusCode::CREATED, Json(submitted)).into_response())
}

pub async fn experimental_for_body(
    State(state): State<Arc<AppState>>,
    Path((make, model)): Path<(String, String)>,
) -> ApiResult<Response> {
    let body = looklab_schema::BodyId::new(&format!("{make}/{model}"))
        .map_err(|_| ApiError::new(ErrorCode::NotFound))?;
    Ok(Json(crate::proposals::experimental_for_body(&state.db, &body).await?).into_response())
}

pub async fn submit_lut(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(ApiError::new(ErrorCode::UnsupportedMediaType));
    }
    let (header_bytes, file_bytes) = looklab_schema::split_lut_proposal(&body)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let payload: SubmitRequest = serde_json::from_slice(header_bytes)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let kind = payload
        .kind
        .parse::<ProposalKind>()
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    let bytes = signing_bytes(&ProposalSigningBody {
        kind,
        payload: &payload.payload,
        fixtures: &payload.fixtures,
    })?;
    let digest = request_digest(RequestDomain::Proposal, &bytes);
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Proposal,
        &digest,
    )
    .await?;
    let credential = actor.credential().clone();
    let challenge = Challenge::new(&decode_nonce(&payload.nonce)?, &digest);
    verify_pow(&state, &credential, challenge, &payload.pow).await?;
    let submitted = crate::proposals::submit(
        &state,
        &credential,
        Submission {
            kind,
            payload: payload.payload,
            fixtures: payload.fixtures,
            lut: Some(file_bytes.to_vec()),
        },
    )
    .await?;
    Ok((axum::http::StatusCode::CREATED, Json(submitted)).into_response())
}

#[derive(Serialize)]
struct ConfirmationSigningBody<'a> {
    proposal_id: &'a str,
    tags: &'a [LabeledTag],
}

#[derive(Deserialize)]
pub struct ConfirmRequest {
    nonce: String,
    session_signature: SessionSignature,
    proposal_id: String,
    tags: Vec<LabeledTag>,
}

pub async fn confirm(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<ConfirmRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let proposal = ProposalId::try_from(payload.proposal_id.clone())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let bytes = signing_bytes(&ConfirmationSigningBody {
        proposal_id: &payload.proposal_id,
        tags: &payload.tags,
    })?;
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Confirmation,
        &request_digest(RequestDomain::ProposalConfirmation, &bytes),
    )
    .await?;
    let view =
        crate::proposals::confirm(&state.db, actor.credential(), &proposal, payload.tags).await?;
    Ok(Json(view).into_response())
}

#[derive(Serialize)]
struct ThreadSigningBody<'a> {
    proposal_id: &'a str,
}

#[derive(Deserialize)]
pub struct ThreadRequest {
    nonce: String,
    session_signature: SessionSignature,
    proposal_id: String,
}

#[derive(Serialize)]
pub struct ThreadResponse {
    messages: Vec<ProposalMessage>,
}

pub async fn thread(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<ThreadRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let proposal = ProposalId::try_from(payload.proposal_id.clone())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let bytes = signing_bytes(&ThreadSigningBody {
        proposal_id: &payload.proposal_id,
    })?;
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::ProposalThread,
        &request_digest(RequestDomain::ProposalThread, &bytes),
    )
    .await?;
    let messages =
        crate::proposals::proposer_thread(&state.db, actor.credential(), &proposal).await?;
    Ok(Json(ThreadResponse { messages }).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeratorMessageRequest {
    nonce: String,
    session_signature: SessionSignature,
    proposal_id: String,
    body: String,
}

pub async fn proposal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let proposal = ProposalId::try_from(id).map_err(|_| ApiError::new(ErrorCode::NotFound))?;
    let view = crate::proposals::view(&state.db, &proposal).await?;
    Ok(Json(view).into_response())
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let proposal = ProposalId::try_from(id).map_err(|_| ApiError::new(ErrorCode::NotFound))?;
    let view = crate::proposals::detail(&state.db, &proposal).await?;
    Ok(Json(view).into_response())
}

pub async fn mod_proposal(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let proposal = ProposalId::try_from(id).map_err(|_| ApiError::new(ErrorCode::NotFound))?;
    let actor = authorize_bodyless(&session, "GET", uri.path(), RequestDomain::ModProposal).await?;
    auth::require_moderator(&state, &actor).await?;
    let record: ModProposal = crate::proposals::moderator_view(&state.db, &proposal).await?;
    Ok(Json(record).into_response())
}

pub async fn mod_message(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<ModeratorMessageRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let proposal = ProposalId::try_from(payload.proposal_id.clone())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Moderation,
        RequestDomain::ModMessage,
        &[payload.proposal_id.as_bytes(), payload.body.as_bytes()],
    )
    .await?;
    auth::require_moderator(&state, &actor).await?;
    crate::proposals::post_message(
        &state.db,
        actor.credential(),
        &proposal,
        MessageAuthor::Moderator,
        &payload.body,
    )
    .await?;
    Ok(Json(Value::Null).into_response())
}

#[derive(Serialize)]
struct ProposerMessageSigningBody<'a> {
    proposal_id: &'a str,
    body: &'a str,
}

#[derive(Deserialize)]
pub struct ProposerMessageRequest {
    nonce: String,
    session_signature: SessionSignature,
    proposal_id: String,
    body: String,
}

pub async fn proposer_message(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<ProposerMessageRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let proposal = ProposalId::try_from(payload.proposal_id.clone())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let bytes = signing_bytes(&ProposerMessageSigningBody {
        proposal_id: &payload.proposal_id,
        body: &payload.body,
    })?;
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::ProposalThread,
        &request_digest(RequestDomain::ProposalThread, &bytes),
    )
    .await?;
    crate::proposals::post_message(
        &state.db,
        actor.credential(),
        &proposal,
        MessageAuthor::Proposer,
        &payload.body,
    )
    .await?;
    Ok(Json(Value::Null).into_response())
}

#[derive(Deserialize)]
pub struct DonateHeader {
    file: String,
    sha256: Sha256Hex,
    size: u64,
    pow: Vec<u64>,
    nonce: String,
    session_signature: SessionSignature,
}

#[derive(Serialize)]
pub struct DonateResponse {
    source: String,
}

pub async fn donate_fixture(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(ApiError::new(ErrorCode::UnsupportedMediaType));
    }
    let (header_bytes, file_bytes) =
        split_fixture_upload(&body).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let header: DonateHeader = serde_json::from_slice(header_bytes)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let upload = FixtureUpload {
        file: header.file.clone(),
        sha256: header.sha256,
        size: header.size,
    };
    upload
        .validate()
        .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
    if file_bytes.len() as u64 != upload.size {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let signing_bytes =
        serde_json::to_vec(&upload).map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let digest = request_digest(RequestDomain::FixtureUpload, &signing_bytes);
    let actor = authorize_digest(
        &state,
        &session,
        &header.nonce,
        &header.session_signature,
        Action::FixtureUpload,
        &digest,
    )
    .await?;
    let credential = actor.credential().clone();
    let challenge = Challenge::new(&decode_nonce(&header.nonce)?, &digest);
    verify_pow(&state, &credential, challenge, &header.pow).await?;

    let hash = BlobHash::of(file_bytes);
    if hash.as_bytes() != upload.sha256.as_bytes() {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let offset = body.len() - file_bytes.len();
    let payload = body.slice(offset..);
    let attempt = BlobAttemptId::new();
    let hashes = [*hash.as_bytes()];
    crate::store::stage_blobs(
        &state.db,
        &attempt,
        &hashes,
        crate::db::now_unix() + crate::store::STAGED_TTL_SECONDS,
    )
    .await?;
    let published = async {
        let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
        if crate::store::intake_blocked_conn(&mut tx, &credential).await? {
            return Err(ApiError::new(ErrorCode::CredentialBlocked));
        }
        if !crate::store::reservation_live(&mut tx, &attempt, 1).await? {
            return Err(ApiError::new(ErrorCode::Busy));
        }
        let store = state.blobs.clone();
        let payload = payload.clone();
        let (mut tx, ()) = crate::blob::write_guarded(tx, move || ((), store.put(hash, &payload)))
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?;
        sqlx::query(
            "INSERT INTO fixture_uploads (sha256, credential_id, file, size, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (sha256, credential_id)
             DO UPDATE SET file = excluded.file, size = excluded.size",
        )
        .bind(hash.as_bytes().as_slice())
        .bind(credential.as_str())
        .bind(&upload.file)
        .bind(i64::try_from(upload.size).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?)
        .bind(crate::db::now_unix())
        .execute(&mut *tx)
        .await?;
        crate::store::clear_staged(&mut tx, &attempt).await?;
        tx.commit().await?;
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(error) = published {
        let _ = crate::store::abandon_staged(&state.db, &attempt).await;
        return Err(error);
    }
    Ok((
        StatusCode::CREATED,
        Json(DonateResponse {
            source: looklab_schema::fixture_source(upload.sha256),
        }),
    )
        .into_response())
}

pub async fn fixture_manifest(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let toml = crate::proposals::fixture_manifest(&state.db).await?;
    Ok((
        [(header::CONTENT_TYPE, "application/toml; charset=utf-8")],
        toml,
    )
        .into_response())
}

fn signing_bytes<T: Serialize>(body: &T) -> ApiResult<Vec<u8>> {
    serde_json::to_vec(body).map_err(|_| ApiError::new(ErrorCode::Internal))
}

async fn verify_pow(
    state: &AppState,
    credential: &crate::ids::CredentialId,
    challenge: Challenge,
    pow: &[u64],
) -> ApiResult<()> {
    let solutions: [u64; POW_K] = pow
        .try_into()
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let row: Option<(String, f64)> = sqlx::query_as(
        "SELECT tier, reputation FROM credentials WHERE id = ? AND status = 'active'",
    )
    .bind(credential.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let Some((tier, reputation)) = row else {
        return Err(ApiError::new(ErrorCode::CredentialUnknown));
    };
    let standing = CredentialStanding {
        tier: crate::trust::Tier::from_db(&tier)
            .ok_or_else(|| ApiError::new(ErrorCode::Internal))?,
        reputation,
    };
    let params = state.trust.pow_params(standing);
    let solutions = PowSolutions::new(solutions);
    tokio::task::spawn_blocking(move || looklab_upload::verify(&challenge, 1, &params, &solutions))
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
        .map_err(|_| ApiError::new(ErrorCode::PowInvalid))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionState {
    Recorded,
}

#[derive(Serialize)]
pub struct DecisionResponse {
    state: DecisionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<SnapshotRecord>,
}

pub async fn decide(
    state: &AppState,
    moderator: &crate::ids::CredentialId,
    proposal: &ProposalId,
    decision: crate::admin::ModDecision,
    reason: &str,
    correction: Option<&str>,
) -> ApiResult<Response> {
    let actor = crate::admin::trust_id(moderator)?;
    let snapshot = crate::proposals::record_review(
        state,
        looklab_trust::Actor::Credential(actor),
        proposal,
        decision,
        reason,
        correction,
    )
    .await?;
    Ok(Json(DecisionResponse {
        state: DecisionState::Recorded,
        snapshot,
    })
    .into_response())
}
