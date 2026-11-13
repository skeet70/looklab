// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::{IntoResponse, Response};
use looklab_upload::{RequestDomain, SessionSignature, request_digest};
use serde::{Deserialize, Serialize};

use crate::api::auth::SessionAuth;
use crate::api::authorize_digest;
use crate::db::now_unix;
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::ContributionId;
use crate::rate_limit::{Action, RateKey};
use crate::state::AppState;
use crate::store;

#[derive(Deserialize)]
pub struct WithdrawRequest {
    nonce: String,
    session_signature: SessionSignature,
    contribution_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawalState {
    Withdrawn,
}

#[derive(Serialize)]
pub struct WithdrawResponse {
    status: WithdrawalState,
    delete_after: i64,
}

pub async fn withdraw(
    State(state): State<Arc<AppState>>,
    session: SessionAuth,
    payload: Result<Json<WithdrawRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(payload) = payload.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let mut contribution_ids = payload
        .contribution_ids
        .into_iter()
        .map(|id| {
            ContributionId::try_from(id).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))
        })
        .collect::<Result<Vec<_>, _>>()?;
    contribution_ids.sort_unstable();
    contribution_ids.dedup();
    if contribution_ids.is_empty() {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    let capacity = contribution_ids
        .iter()
        .map(|id| id.as_str().len())
        .sum::<usize>()
        + contribution_ids.len().saturating_sub(1);
    let mut canonical = String::with_capacity(capacity);
    for id in &contribution_ids {
        if !canonical.is_empty() {
            canonical.push('\n');
        }
        canonical.push_str(id.as_str());
    }
    let digest = request_digest(RequestDomain::Withdraw, canonical.as_bytes());
    let actor = authorize_digest(
        &state,
        &session,
        &payload.nonce,
        &payload.session_signature,
        &digest,
    )
    .await?;
    if !state.rate_limiter.check(&RateKey::Action {
        action: Action::Withdraw,
        credential: actor.credential().clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }

    let delete_after = now_unix() + i64::from(state.config.blob_retention_days) * 86_400;
    let delete_after = store::withdraw(
        &state.db,
        &contribution_ids,
        actor.credential(),
        delete_after,
        &state.manuals,
    )
    .await?
    .ok_or_else(|| ApiError::new(ErrorCode::ContributionUnknown))?;

    Ok(Json(WithdrawResponse {
        status: WithdrawalState::Withdrawn,
        delete_after,
    })
    .into_response())
}
