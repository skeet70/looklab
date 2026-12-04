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

use crate::api::auth::{ActingCredential, MAX_SIGNATURE_SKEW_SECONDS, SessionAuth};
use crate::db::now_unix;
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
    let challenge = Challenge::new(&nonce, digest);
    let actor = session
        .authorize_without_touch(challenge.as_bytes(), signature)
        .await?;
    consume_nonce(state, &nonce).await?;
    if !state.rate_limiter.check(&RateKey::GlobalSigned) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    if !state.rate_limiter.check(&RateKey::Action {
        action,
        credential: actor.credential().clone(),
    }) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    session.touch().await;
    Ok(actor)
}

/// A bodyless request: its signature covers the method, the path and a Unix
/// time within [`MAX_SIGNATURE_SKEW_SECONDS`], and it does not extend the idle
/// expiry.
pub(crate) async fn authorize_bodyless(
    session: &SessionAuth,
    method: &str,
    path: &str,
    domain: RequestDomain,
) -> ApiResult<ActingCredential> {
    let time = session
        .header_time()
        .ok_or_else(|| ApiError::new(ErrorCode::SignatureInvalid))?;
    if now_unix().abs_diff(time) > MAX_SIGNATURE_SKEW_SECONDS.unsigned_abs() {
        return Err(ApiError::new(ErrorCode::ClockSkew));
    }
    let time = time.to_string();
    let digest = request_digest(
        domain,
        &bind(&[method.as_bytes(), path.as_bytes(), time.as_bytes()]),
    );
    let signature = session
        .header_signature()
        .ok_or_else(|| ApiError::new(ErrorCode::SignatureInvalid))?;
    session
        .authorize_without_touch(digest.as_bytes(), &signature)
        .await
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
