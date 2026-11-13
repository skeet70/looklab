// SPDX-License-Identifier: AGPL-3.0-or-later

pub mod admin;
pub mod auth;
pub mod body_context;
pub mod bounties;
pub mod cards;
pub mod client_errors;
pub mod manual;
pub mod moderation;
pub mod passkey;
pub mod proposals;
pub mod public;
pub mod session;
pub mod upload;
pub mod withdraw;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use looklab_upload::{
    Challenge, ManifestHash, Nonce, RequestDomain, SessionSignature, bind, request_digest,
};

use crate::api::auth::{ActingCredential, SessionAuth};
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::rate_limit::{Action, RateKey};
use crate::state::AppState;
use crate::store::{self, ConsumeNonce};

pub(crate) async fn consume_nonce(state: &AppState, nonce: &Nonce) -> ApiResult<()> {
    match store::consume_nonce(&state.db, nonce).await? {
        ConsumeNonce::Ok => Ok(()),
        ConsumeNonce::Unknown => Err(ApiError::new(ErrorCode::NonceUnknown)),
        ConsumeNonce::Expired => Err(ApiError::new(ErrorCode::NonceExpired)),
        ConsumeNonce::Replayed => Err(ApiError::new(ErrorCode::NonceReplayed)),
    }
}

pub(crate) fn decode_nonce(value: &str) -> ApiResult<Nonce> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    Nonce::from_slice(&bytes).ok_or_else(|| ApiError::new(ErrorCode::MalformedEnvelope))
}

/// Consumes the nonce, checks the global budget and verifies the session
/// signature over `digest`.
pub(crate) async fn authorize_digest(
    state: &AppState,
    session: &SessionAuth,
    nonce: &str,
    signature: &SessionSignature,
    action: Action,
    digest: &ManifestHash,
) -> ApiResult<ActingCredential> {
    let nonce = decode_nonce(nonce)?;
    consume_nonce(state, &nonce).await?;
    if !state.rate_limiter.check(&RateKey::GlobalSigned) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    let challenge = Challenge::new(&nonce, digest);
    let actor = session.authorize(challenge.as_bytes(), signature).await?;
    if !state.rate_limiter.check(&RateKey::Action {
        action,
        credential: actor.credential().clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    Ok(actor)
}

/// The same over `bind(parts)` in `domain`.
pub(crate) async fn authorize_bound(
    state: &AppState,
    session: &SessionAuth,
    nonce: &str,
    signature: &SessionSignature,
    action: Action,
    domain: RequestDomain,
    parts: &[&[u8]],
) -> ApiResult<ActingCredential> {
    authorize_digest(
        state,
        session,
        nonce,
        signature,
        action,
        &request_digest(domain, &bind(parts)),
    )
    .await
}
