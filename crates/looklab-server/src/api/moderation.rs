// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use looklab_trust::Actor;
use looklab_upload::{RequestDomain, SessionSignature};
use serde::Deserialize;

use crate::admin::{self, ModDecision, ModQueue};
use crate::api::auth::{self, SessionAuth};
use crate::api::{authorize_bodyless, authorize_bound};
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{ContributionId, CredentialId, ProposalId};
use crate::rate_limit::Action;
use crate::state::AppState;

pub async fn queue(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    let actor = authorize_bodyless(&session, "GET", uri.path(), RequestDomain::ModQueue).await?;
    auth::require_moderator(&state, &actor).await?;
    let tier = auth::roles(&state, actor.credential()).await?.tier;
    let queue: ModQueue = admin::mod_queue(&state.db, tier, state.manuals.catalog()).await?;
    Ok(Json(queue).into_response())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListingAction {
    Hide,
    Remove,
    Relist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookAction {
    Listing(ListingAction),
    Revert,
    ReAnchor,
}

impl LookAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Listing(ListingAction::Hide) => "hide",
            Self::Listing(ListingAction::Remove) => "remove",
            Self::Listing(ListingAction::Relist) => "relist",
            Self::Revert => "revert",
            Self::ReAnchor => "reanchor",
        }
    }
}

impl std::str::FromStr for LookAction {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "hide" => Ok(Self::Listing(ListingAction::Hide)),
            "remove" => Ok(Self::Listing(ListingAction::Remove)),
            "relist" => Ok(Self::Listing(ListingAction::Relist)),
            "revert" => Ok(Self::Revert),
            "reanchor" => Ok(Self::ReAnchor),
            _ => Err(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListingRequest {
    nonce: String,
    session_signature: SessionSignature,
    look: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevertRequest {
    nonce: String,
    session_signature: SessionSignature,
    look: String,
    target_version: u32,
    #[serde(default)]
    rejected_contributions: Vec<String>,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeBlockRequest {
    nonce: String,
    session_signature: SessionSignature,
    credential: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialEvidenceRequest {
    nonce: String,
    session_signature: SessionSignature,
    credential: String,
    action: looklab_publish::CredentialEvidenceAction,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReAnchorRequest {
    nonce: String,
    session_signature: SessionSignature,
    look: String,
    version: u32,
    reason: String,
}

pub async fn look_listing(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    Path(action): Path<String>,
    payload: Result<Json<serde_json::Value>, JsonRejection>,
) -> ApiResult<Response> {
    let action: LookAction = action
        .parse()
        .map_err(|()| ApiError::new(ErrorCode::NotFound))?;
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let malformed = || ApiError::new(ErrorCode::MalformedEnvelope);
    match action {
        LookAction::Revert => {
            let request: RevertRequest =
                serde_json::from_value(payload).map_err(|_| malformed())?;
            let look = looklab_upload::LookSlug::try_from(request.look).map_err(|_| malformed())?;
            let rejected = request
                .rejected_contributions
                .iter()
                .map(|id| ContributionId::try_from(id.as_str()).map_err(|_| malformed()))
                .collect::<Result<Vec<_>, _>>()?;
            let version = request.target_version.to_string();
            let mut parts: Vec<&[u8]> = vec![
                action.as_str().as_bytes(),
                look.as_str().as_bytes(),
                version.as_bytes(),
            ];
            parts.extend(rejected.iter().map(|id| id.as_str().as_bytes()));
            parts.push(request.reason.as_bytes());
            let actor = authorize_bound(
                &state,
                &session,
                &request.nonce,
                &request.session_signature,
                Action::Moderation,
                RequestDomain::ModLook,
                &parts,
            )
            .await?;
            auth::require_moderator(&state, &actor).await?;
            let record = admin::revert(
                &state.db,
                &state.config.blob_dir,
                Actor::Credential(admin::trust_id(actor.credential())?),
                &look,
                request.target_version,
                &rejected,
                &request.reason,
            )
            .await?;
            Ok(Json(record).into_response())
        }
        LookAction::ReAnchor => {
            let request: ReAnchorRequest =
                serde_json::from_value(payload).map_err(|_| malformed())?;
            let look = looklab_upload::LookSlug::try_from(request.look).map_err(|_| malformed())?;
            let version = request.version.to_string();
            let actor = authorize_bound(
                &state,
                &session,
                &request.nonce,
                &request.session_signature,
                Action::Moderation,
                RequestDomain::ModLook,
                &[
                    action.as_str().as_bytes(),
                    look.as_str().as_bytes(),
                    version.as_bytes(),
                    request.reason.as_bytes(),
                ],
            )
            .await?;
            auth::require_moderator(&state, &actor).await?;
            let record = admin::reanchor(
                &state.db,
                Actor::Credential(admin::trust_id(actor.credential())?),
                &look,
                request.version,
                &request.reason,
            )
            .await?;
            Ok(Json(record).into_response())
        }
        LookAction::Listing(listing) => {
            let request: ListingRequest =
                serde_json::from_value(payload).map_err(|_| malformed())?;
            let look = looklab_upload::LookSlug::try_from(request.look).map_err(|_| malformed())?;
            let actor = authorize_bound(
                &state,
                &session,
                &request.nonce,
                &request.session_signature,
                Action::Moderation,
                RequestDomain::ModLook,
                &[
                    action.as_str().as_bytes(),
                    look.as_str().as_bytes(),
                    request.reason.as_bytes(),
                ],
            )
            .await?;
            auth::require_moderator(&state, &actor).await?;
            let record = match listing {
                ListingAction::Hide => {
                    admin::hide_look(&state.db, actor.credential(), &look, &request.reason).await?
                }
                ListingAction::Remove => {
                    admin::remove_look(&state.db, actor.credential(), &look, &request.reason)
                        .await?
                }
                ListingAction::Relist => {
                    admin::relist_look(&state.db, actor.credential(), &look, &request.reason)
                        .await?
                }
            };
            Ok(Json(record).into_response())
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRequest {
    nonce: String,
    session_signature: SessionSignature,
    proposal_id: String,
    decision: ModDecision,
    reason: String,
    correction: Option<String>,
}

pub async fn decision(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<DecisionRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let proposal = ProposalId::try_from(payload.proposal_id)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let mut parts = vec![
        proposal.as_str().as_bytes(),
        payload.decision.as_str().as_bytes(),
        payload.reason.as_bytes(),
    ];
    parts.extend(payload.correction.as_deref().map(str::as_bytes));
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Moderation,
        RequestDomain::ModDecision,
        &parts,
    )
    .await?;
    auth::require_moderator(&state, &actor).await?;
    crate::api::proposals::decide(
        &state,
        actor.credential(),
        &proposal,
        payload.decision,
        &payload.reason,
        payload.correction.as_deref(),
    )
    .await
}

pub async fn block_intake(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<IntakeBlockRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let credential = CredentialId::try_from(payload.credential.as_str())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Moderation,
        RequestDomain::ModBlock,
        &[credential.as_str().as_bytes(), payload.reason.as_bytes()],
    )
    .await?;
    auth::require_moderator(&state, &actor).await?;
    let record = admin::block_intake(
        &state.db,
        Actor::Credential(admin::trust_id(actor.credential())?),
        &credential,
        &payload.reason,
    )
    .await?;
    Ok(Json(record).into_response())
}

pub async fn review_credential_evidence(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
    Path(credential): Path<String>,
) -> ApiResult<Response> {
    let actor = authorize_bodyless(
        &session,
        "GET",
        uri.path(),
        RequestDomain::ModCredentialReview,
    )
    .await?;
    let credential = CredentialId::try_from(credential)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let review = admin::review_credential_evidence(
        &state.db,
        Actor::Credential(admin::trust_id(actor.credential())?),
        &credential,
    )
    .await?;
    Ok(Json(review).into_response())
}

pub async fn set_credential_evidence(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<CredentialEvidenceRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let credential = CredentialId::try_from(payload.credential)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Moderation,
        RequestDomain::ModCredentialEvidence,
        &[
            credential.as_str().as_bytes(),
            payload.action.as_str().as_bytes(),
            payload.reason.as_bytes(),
        ],
    )
    .await?;
    let status = admin::set_credential_evidence(
        &state.db,
        Actor::Credential(admin::trust_id(actor.credential())?),
        &credential,
        payload.action,
        &payload.reason,
    )
    .await?;
    Ok(Json(status).into_response())
}
