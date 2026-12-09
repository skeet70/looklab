// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sign-in, session restore and revocation ([docs/05 §2](../../../docs/05-trust-and-integrity.md)).

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use looklab_upload::{Nonce, RequestDomain, SendManifestHash};
use serde::Serialize;

use crate::api::auth::{self, SessionAuth};
use crate::api::authorize_bodyless;
use crate::db::now_unix;
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{CredentialId, StatusToken};
use crate::state::AppState;
use crate::store;
use crate::trust::Tier;
use crate::verify::SignInRequest;

#[derive(Serialize)]
pub struct SessionResponse {
    status_token: String,
    expires_at: i64,
    roles: Vec<looklab_trust::Role>,
    tier: Tier,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_handle: Option<String>,
}

pub async fn session(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<SignInRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let token = StatusToken::generate().map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let expires_at = now_unix() + state.config.session_idle;
    let credential = auth::verify_sign_in(&state, &payload, &token, expires_at).await?;
    session_response(&state, &credential, &token, expires_at).await
}

pub async fn restore_session(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    let actor = authorize_bodyless(&session, "GET", uri.path(), RequestDomain::SessionRead).await?;
    let expires_at: i64 =
        sqlx::query_scalar("SELECT expires_at FROM sessions WHERE token_hash = ?")
            .bind(session.token_hash().as_bytes().as_slice())
            .fetch_one(&state.db)
            .await?;
    session_response(&state, actor.credential(), session.token(), expires_at).await
}

async fn session_response(
    state: &AppState,
    credential: &CredentialId,
    token: &StatusToken,
    expires_at: i64,
) -> ApiResult<Response> {
    let standing = auth::roles(state, credential).await?;
    let display_handle: Option<String> =
        sqlx::query_scalar("SELECT display_handle FROM credentials WHERE id = ?")
            .bind(credential.as_str())
            .fetch_one(&state.db)
            .await?;
    Ok(Json(SessionResponse {
        status_token: token.as_str().to_owned(),
        expires_at,
        roles: standing.roles,
        tier: standing.tier,
        display_handle,
    })
    .into_response())
}

#[derive(Serialize)]
pub struct OwnStatusResponse {
    credential: CredentialId,
    activities: Vec<store::ActivityFeed>,
}

/// The signed-in browser's own contribution status.
pub async fn own_status(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    let actor =
        authorize_bodyless(&session, "GET", uri.path(), RequestDomain::ContributionFeed).await?;
    let activities = store::status_feed(&state.db, actor.credential()).await?;
    Ok(Json(OwnStatusResponse {
        credential: actor.credential().clone(),
        activities,
    })
    .into_response())
}

/// The presenting credential's authoritative receipts for one send.
pub async fn send_status(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
    Path((nonce, manifest_hash)): Path<(String, String)>,
) -> ApiResult<Response> {
    let actor = authorize_bodyless(&session, "GET", uri.path(), RequestDomain::SendStatus).await?;
    let nonce = Nonce::from_bytes(decode_status_hex(&nonce)?);
    let manifest_hash = SendManifestHash::from_bytes(decode_status_hex(&manifest_hash)?);
    let status = store::send_status(&state.db, &nonce, &manifest_hash, actor.credential())
        .await?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound))?;
    Ok(Json(status).into_response())
}

fn decode_status_hex(value: &str) -> ApiResult<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    }
    Ok(bytes)
}

/// Revokes the presenting session only.
pub async fn revoke_session(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    authorize_bodyless(
        &session,
        "DELETE",
        uri.path(),
        RequestDomain::SessionRevokeOne,
    )
    .await?;
    let mut tx = state.db.begin().await?;
    store::revoke_session(&mut tx, session.token_hash()).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Revokes every session of the presenting credential.
pub async fn revoke_all_sessions(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    uri: Uri,
) -> ApiResult<Response> {
    let actor =
        authorize_bodyless(&session, "POST", uri.path(), RequestDomain::SessionRevoke).await?;
    let mut tx = state.db.begin().await?;
    store::revoke_sessions(&mut tx, actor.credential()).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
