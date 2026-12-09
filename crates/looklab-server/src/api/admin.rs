// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use looklab_trust::{Actor, Grant, Scope};
use looklab_upload::{RequestDomain, SessionSignature};
use serde::Deserialize;

use crate::admin::{self, RootAdmissionRecord, RootRevocation, trust_id};
use crate::api::auth::{self, SessionAuth};
use crate::api::{authorize_bodyless, authorize_bound};
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{ContributionId, CredentialId, RootAdmissionId};
use crate::rate_limit::Action;
use crate::root_context;
use crate::state::AppState;

fn scope_bytes(scope: &Option<Scope>) -> Result<Vec<u8>, ApiError> {
    match scope {
        Some(scope) => {
            serde_json::to_vec(scope).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))
        }
        None => Ok(Vec::new()),
    }
}

fn parse_credential(value: &str) -> ApiResult<CredentialId> {
    CredentialId::try_from(value).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))
}

#[derive(Deserialize)]
pub struct GrantRequest {
    nonce: String,
    session_signature: SessionSignature,
    subject: String,
    grant: Grant,
    scope: Option<Scope>,
    reason: String,
}

pub async fn grant(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<GrantRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let subject = parse_credential(&payload.subject)?;
    let scope_bytes = scope_bytes(&payload.scope)?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Admin,
        RequestDomain::Grant,
        &[
            subject.as_str().as_bytes(),
            admin::grant_str(payload.grant).as_bytes(),
            &scope_bytes,
            payload.reason.as_bytes(),
        ],
    )
    .await?;
    auth::require_admin(&state, &actor).await?;
    let record = admin::grant_credential(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &subject,
        payload.grant,
        payload.scope,
        &payload.reason,
    )
    .await?;
    Ok(Json(record).into_response())
}

#[derive(Deserialize)]
pub struct RevokeGrantRequest {
    nonce: String,
    session_signature: SessionSignature,
    subject: String,
    grant: Grant,
    reason: String,
}

pub async fn revoke_grant(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<RevokeGrantRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let subject = parse_credential(&payload.subject)?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Admin,
        RequestDomain::RevokeGrant,
        &[
            subject.as_str().as_bytes(),
            admin::grant_str(payload.grant).as_bytes(),
            payload.reason.as_bytes(),
        ],
    )
    .await?;
    auth::require_admin(&state, &actor).await?;
    let record = admin::revoke_grant(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &subject,
        payload.grant,
        &payload.reason,
    )
    .await?;
    Ok(Json(record).into_response())
}

#[derive(Deserialize)]
pub struct EndorseRequest {
    nonce: String,
    session_signature: SessionSignature,
    subject: String,
    scope: Scope,
    reason: String,
    #[serde(default)]
    evidence: Vec<String>,
}

pub async fn endorse(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<EndorseRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let subject = parse_credential(&payload.subject)?;
    let scope_bytes = serde_json::to_vec(&payload.scope)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let evidence_bytes = serde_json::to_vec(&payload.evidence)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Endorse,
        RequestDomain::Endorse,
        &[
            subject.as_str().as_bytes(),
            &scope_bytes,
            payload.reason.as_bytes(),
            &evidence_bytes,
        ],
    )
    .await?;
    auth::require_seeder(&state, &actor).await?;
    let record = admin::endorse(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &subject,
        payload.scope,
        &payload.reason,
        payload.evidence,
    )
    .await?;
    Ok(Json(record).into_response())
}

#[derive(Deserialize)]
pub struct RevokeEndorsementRequest {
    nonce: String,
    session_signature: SessionSignature,
    subject: String,
    reason: String,
}

pub async fn revoke_endorsement(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<RevokeEndorsementRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let subject = parse_credential(&payload.subject)?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Endorse,
        RequestDomain::RevokeEndorsement,
        &[subject.as_str().as_bytes(), payload.reason.as_bytes()],
    )
    .await?;
    auth::require_seeder_or_admin(&state, &actor).await?;
    let revoked = admin::revoke_endorsement(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &subject,
        &payload.reason,
    )
    .await?;
    Ok(Json(revoked).into_response())
}

#[derive(Deserialize)]
pub struct AdmitRootRequest {
    nonce: String,
    session_signature: SessionSignature,
    contribution_id: String,
    scope: Scope,
    reason: String,
}

pub async fn admit_root(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<AdmitRootRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let contribution = ContributionId::try_from(payload.contribution_id)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let scope_bytes = serde_json::to_vec(&payload.scope)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Root,
        RequestDomain::AdmitRoot,
        &[
            contribution.as_str().as_bytes(),
            &scope_bytes,
            payload.reason.as_bytes(),
        ],
    )
    .await?;
    auth::require_seeder(&state, &actor).await?;
    let record: RootAdmissionRecord = admin::admit_root(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &contribution,
        payload.scope,
        &payload.reason,
    )
    .await?;
    Ok(Json(record).into_response())
}

#[derive(Deserialize)]
pub struct PrepareRootContextRequest {
    nonce: String,
    session_signature: SessionSignature,
    contribution_id: String,
    scope: Scope,
}

pub async fn prepare_root_context(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<PrepareRootContextRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let contribution = ContributionId::try_from(payload.contribution_id)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let scope_bytes = serde_json::to_vec(&payload.scope)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Root,
        RequestDomain::PrepareRootContext,
        &[contribution.as_str().as_bytes(), &scope_bytes],
    )
    .await?;
    auth::require_seeder(&state, &actor).await?;
    admin::authorize_root_preparation(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &contribution,
        &payload.scope,
    )
    .await?;
    let status =
        root_context::request_preparation(&state.db, &contribution, &payload.scope).await?;
    Ok(Json(status).into_response())
}

pub async fn pending_roots(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    let actor =
        authorize_bodyless(&session, "GET", uri.path(), RequestDomain::PendingRoots).await?;
    auth::require_seeder(&state, &actor).await?;
    let actor_id = trust_id(actor.credential())?;
    let mut visible = Vec::new();
    for mut proposal in root_context::pending_proposals(&state.db).await? {
        match admin::authorize_root_preparation(
            &state.db,
            Actor::Credential(actor_id),
            &proposal.contribution_id,
            &proposal.scope,
        )
        .await
        {
            Ok(()) => {
                // The exact digest is disclosed only in the explicit context preflight.
                proposal.digest = None;
                visible.push(proposal);
            }
            Err(
                admin::AdminError::NotAuthorized
                | admin::AdminError::UnknownContribution
                | admin::AdminError::IneligibleContribution
                | admin::AdminError::UnknownCredential,
            ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Json(visible).into_response())
}

#[derive(Deserialize)]
pub struct AdmitRootBoundRequest {
    nonce: String,
    session_signature: SessionSignature,
    contribution_id: String,
    scope: Scope,
    reason: String,
    // A null value deliberately signs a pending proposal, not an admission.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    binding_digest: Option<String>,
}

pub async fn admit_root_bound(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<AdmitRootBoundRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let contribution = ContributionId::try_from(payload.contribution_id)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let scope_bytes = serde_json::to_vec(&payload.scope)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    if payload
        .binding_digest
        .as_ref()
        .is_some_and(|digest| digest.is_empty())
    {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Root,
        RequestDomain::AdmitRootBound,
        &[
            contribution.as_str().as_bytes(),
            &scope_bytes,
            payload.reason.as_bytes(),
            payload
                .binding_digest
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        ],
    )
    .await?;
    auth::require_seeder(&state, &actor).await?;
    let outcome = admin::admit_root_bound(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &contribution,
        payload.scope,
        &payload.reason,
        payload.binding_digest.as_deref(),
    )
    .await?;
    let response = match outcome {
        admin::RootAdmissionOutcome::Pending(_) => {
            serde_json::json!({"status": "awaiting_context"})
        }
        admin::RootAdmissionOutcome::Admitted(record) => {
            serde_json::json!({"status": "admitted", "admission": record})
        }
    };
    Ok(Json(response).into_response())
}

#[derive(Deserialize)]
pub struct RevokeRootRequest {
    nonce: String,
    session_signature: SessionSignature,
    root_admission_id: String,
    reason: String,
}

pub async fn revoke_root(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<RevokeRootRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let root = RootAdmissionId::try_from(payload.root_admission_id)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let actor = authorize_bound(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        Action::Root,
        RequestDomain::RevokeRoot,
        &[root.as_str().as_bytes(), payload.reason.as_bytes()],
    )
    .await?;
    auth::require_seeder_or_admin(&state, &actor).await?;
    let revoked: RootRevocation = admin::revoke_root(
        &state.db,
        Actor::Credential(trust_id(actor.credential())?),
        &root,
        &payload.reason,
    )
    .await?;
    Ok(Json(revoked).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_approval_requires_explicit_null_binding() {
        let mut payload = serde_json::json!({
            "nonce": "nonce",
            "session_signature": SessionSignature::from_bytes([0; 64]),
            "contribution_id": "01234567-89ab-cdef-0123-456789abcdef",
            "scope": Scope::new([looklab_trust::ScopeRule::new(None, None)]),
            "reason": "reference data"
        });
        assert!(serde_json::from_value::<AdmitRootBoundRequest>(payload.clone()).is_err());
        payload["binding_digest"] = serde_json::Value::Null;
        assert!(
            serde_json::from_value::<AdmitRootBoundRequest>(payload.clone())
                .unwrap()
                .binding_digest
                .is_none()
        );
        payload["binding_digest"] = serde_json::json!("exact-binding");
        assert_eq!(
            serde_json::from_value::<AdmitRootBoundRequest>(payload)
                .unwrap()
                .binding_digest
                .as_deref(),
            Some("exact-binding")
        );
    }
}
