// SPDX-License-Identifier: AGPL-3.0-or-later
//! The one session extractor: token lookup, expiry, revocation and session-key
//! signature verification ([docs/05 §2](../../../docs/05-trust-and-integrity.md)).
//!
//! [`Actor`] has no constructor outside this module, so a handler can only act
//! after [`SessionAuth::authorize`] has verified a signature over the request's
//! canonical digest.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use looklab_trust::Role;
use looklab_upload::{Challenge, SessionSignature};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};

use crate::db::now_unix;
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{CredentialId, RawCredentialId, StatusToken, TokenHash};
use crate::rate_limit::{Action, RateKey};
use crate::state::AppState;
use crate::store;
use crate::trust::Tier;
use crate::verify::{SignInRequest, verify_assertion};

/// The header a bodyless request carries its session-key signature in.
pub(crate) const SIGNATURE_HEADER: &str = "x-looklab-signature";

/// The header a bodyless request carries the signed Unix time in.
pub(crate) const SIGNATURE_TIME_HEADER: &str = "x-looklab-time";

/// How far a bodyless request's signed time may be from the server clock.
pub(crate) const MAX_SIGNATURE_SKEW_SECONDS: i64 = 120;

/// How often an authorized request rewrites `last_used_at`.
const TOUCH_INTERVAL_SECONDS: i64 = 3600;

/// A token-authenticated session whose request signature has not been checked yet.
pub(crate) struct SessionAuth {
    state: Arc<AppState>,
    token: StatusToken,
    token_hash: TokenHash,
    credential: CredentialId,
    key: VerifyingKey,
    header_signature: Option<SessionSignature>,
    header_time: Option<i64>,
    issued_at: i64,
    expires_at: i64,
    last_used_at: Option<i64>,
}

/// The credential a verified request acts as.
pub(crate) struct ActingCredential {
    credential: CredentialId,
}

impl ActingCredential {
    pub fn credential(&self) -> &CredentialId {
        &self.credential
    }
}

impl core::fmt::Debug for ActingCredential {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_tuple("ActingCredential")
            .field(&self.credential)
            .finish()
    }
}

impl SessionAuth {
    pub fn token_hash(&self) -> &TokenHash {
        &self.token_hash
    }

    pub fn token(&self) -> &StatusToken {
        &self.token
    }

    /// Verifies without extending the idle expiry, for a request whose
    /// signature a replay could reuse within the skew window.
    pub async fn authorize_without_touch(
        &self,
        digest: &[u8; 32],
        signature: &SessionSignature,
    ) -> ApiResult<ActingCredential> {
        self.verify(digest, signature)
    }

    fn verify(
        &self,
        digest: &[u8; 32],
        signature: &SessionSignature,
    ) -> ApiResult<ActingCredential> {
        let signature = Signature::from_slice(signature.as_bytes())
            .map_err(|_| ApiError::new(ErrorCode::SignatureInvalid))?;
        self.key
            .verify(digest, &signature)
            .map_err(|_| ApiError::new(ErrorCode::SignatureInvalid))?;
        Ok(ActingCredential {
            credential: self.credential.clone(),
        })
    }

    /// The signed Unix time a bodyless request carried, if any.
    pub fn header_time(&self) -> Option<i64> {
        self.header_time
    }

    /// The signature a bodyless request carried in its header.
    pub fn header_signature(&self) -> Option<SessionSignature> {
        self.header_signature
    }

    pub(crate) async fn touch(&self) {
        let now = now_unix();
        let idle = self.state.config.session_idle;
        let absolute = self
            .issued_at
            .saturating_add(self.state.config.session_absolute);
        let extended = (now + idle).min(absolute);
        let expiry_short = self.expires_at < now + idle - 86_400;
        let usage_stale = self
            .last_used_at
            .is_none_or(|used| now - used >= TOUCH_INTERVAL_SECONDS);
        if !expiry_short && !usage_stale {
            return;
        }
        let expires_at = if expiry_short {
            extended
        } else {
            self.expires_at
        };
        if let Err(error) =
            store::touch_session(&self.state.db, &self.token_hash, expires_at, now).await
        {
            tracing::warn!(kind = "session touch", %error, "session touch failed");
        }
    }
}

impl FromRequestParts<Arc<AppState>> for SessionAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let token = bearer_token(&parts.headers)?;
        let row = store::session_for_token(&state.db, &token.hash())
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?
            .ok_or_else(|| ApiError::new(ErrorCode::TokenUnknown))?;
        let key = session_key(&row)?;
        let header_signature = parts
            .headers
            .get(SIGNATURE_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(SessionSignature::from_base64url);
        let header_time = parts
            .headers
            .get(SIGNATURE_TIME_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(canonical_unix_time);
        Ok(Self {
            state: state.clone(),
            token_hash: token.hash(),
            token,
            credential: row.credential.clone(),
            key,
            header_signature,
            header_time,
            issued_at: row.issued_at,
            expires_at: row.expires_at,
            last_used_at: row.last_used_at,
        })
    }
}

/// Parses the only header spelling a bodyless signature may cover: the
/// canonical decimal Unix time, without a sign, leading zeroes or whitespace.
pub(crate) fn canonical_unix_time(value: &str) -> Option<i64> {
    let time = value.parse::<i64>().ok()?;
    (time >= 0 && time.to_string() == value).then_some(time)
}

fn session_key(row: &store::SessionRow) -> ApiResult<VerifyingKey> {
    if row.revoked_at.is_some() {
        return Err(ApiError::new(ErrorCode::TokenUnknown));
    }
    if row.expires_at <= now_unix() {
        return Err(ApiError::new(ErrorCode::SessionExpired));
    }
    let public_key = row
        .public_key
        .as_deref()
        .ok_or_else(|| ApiError::new(ErrorCode::TokenUnknown))?;
    VerifyingKey::from_sec1_bytes(public_key).map_err(|_| ApiError::new(ErrorCode::TokenUnknown))
}

pub(crate) fn bearer_token(headers: &axum::http::HeaderMap) -> ApiResult<StatusToken> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| ApiError::new(ErrorCode::TokenUnknown))?;
    StatusToken::from_base64url(value).ok_or_else(|| ApiError::new(ErrorCode::TokenUnknown))
}

#[derive(Debug, Clone)]
pub(crate) struct Roles {
    pub tier: Tier,
    pub roles: Vec<Role>,
}

impl Roles {
    fn is_admin(&self) -> bool {
        self.roles.contains(&Role::Admin)
    }

    fn is_moderator(&self) -> bool {
        self.roles.contains(&Role::Moderator)
    }

    fn is_seeder(&self) -> bool {
        self.tier == Tier::Seeder
    }
}

pub(crate) async fn roles(state: &AppState, credential: &CredentialId) -> ApiResult<Roles> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT tier, roles FROM credentials WHERE id = ? AND status = 'active'")
            .bind(credential.as_str())
            .fetch_optional(&state.db)
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let Some((tier, roles)) = row else {
        return Err(ApiError::new(ErrorCode::Forbidden));
    };
    Ok(Roles {
        tier: Tier::from_db(&tier).ok_or_else(|| ApiError::new(ErrorCode::Internal))?,
        roles: serde_json::from_str(&roles).map_err(|_| ApiError::new(ErrorCode::Internal))?,
    })
}

pub(crate) async fn require_admin(state: &AppState, actor: &ActingCredential) -> ApiResult<()> {
    if !roles(state, actor.credential()).await?.is_admin() {
        return Err(ApiError::new(ErrorCode::Forbidden));
    }
    Ok(())
}

pub(crate) async fn require_seeder(state: &AppState, actor: &ActingCredential) -> ApiResult<()> {
    if !roles(state, actor.credential()).await?.is_seeder() {
        return Err(ApiError::new(ErrorCode::Forbidden));
    }
    Ok(())
}

pub(crate) async fn require_seeder_or_admin(
    state: &AppState,
    actor: &ActingCredential,
) -> ApiResult<()> {
    let roles = roles(state, actor.credential()).await?;
    if !roles.is_seeder() && !roles.is_admin() {
        return Err(ApiError::new(ErrorCode::Forbidden));
    }
    Ok(())
}

pub(crate) async fn require_moderator(state: &AppState, actor: &ActingCredential) -> ApiResult<()> {
    let roles = roles(state, actor.credential()).await?;
    if !roles.is_moderator() && !roles.is_admin() {
        return Err(ApiError::new(ErrorCode::Forbidden));
    }
    Ok(())
}

/// The single passkey verification left: sign-in, which certifies the session key.
pub(crate) async fn verify_sign_in(
    state: &AppState,
    request: &SignInRequest,
    token: &StatusToken,
    expires_at: i64,
) -> ApiResult<CredentialId> {
    let (assertion, nonce) = request.decode()?;
    let public_key = request.public_key()?;
    VerifyingKey::from_sec1_bytes(public_key.as_bytes())
        .map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
    let raw_id = RawCredentialId::new(assertion.credential_id.clone());
    crate::api::consume_nonce(state, &nonce).await?;
    if !state.rate_limiter.check(&RateKey::GlobalSigned) {
        return Err(ApiError::new(ErrorCode::RateLimited));
    }
    let stored = store::find_credential(&state.db, raw_id.as_slice())
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let (original, existing, revision) = match stored {
        Some(credential) => (
            credential.passkey,
            Some(credential.id),
            Some(credential.revision),
        ),
        None => {
            if store::credential_exists(&state.db, raw_id.as_slice()).await? {
                return Err(ApiError::new(ErrorCode::CredentialUnknown));
            }
            let (passkey, _) = state
                .pending_credential(raw_id.as_slice())
                .ok_or_else(|| ApiError::new(ErrorCode::CredentialUnknown))?;
            (passkey, None, None)
        }
    };
    let digest = looklab_upload::request_digest(looklab_upload::RequestDomain::Session, &[]);
    let challenge = Challenge::for_sign_in(&nonce, &digest, public_key.as_bytes());
    let passkey = verify_assertion(
        &original,
        &assertion,
        challenge,
        &state.config.origin,
        &state.config.rp_id,
    )
    .map_err(|_| ApiError::new(ErrorCode::SignatureInvalid))?;
    let credential = match existing {
        Some(credential) => {
            if !state.rate_limiter.check(&RateKey::Action {
                action: Action::Session,
                credential: credential.clone(),
            }) {
                return Err(ApiError::new(ErrorCode::RateLimited));
            }
            let revision = revision.ok_or_else(|| ApiError::new(ErrorCode::Internal))?;
            match store::update_credential_passkey(&state.db, &credential, &passkey, &revision)
                .await
            {
                Ok(store::CredentialUpdate::Applied) => {}
                Ok(store::CredentialUpdate::Stale) => {
                    return Err(ApiError::new(ErrorCode::SignatureInvalid));
                }
                Err(_) => return Err(ApiError::new(ErrorCode::Internal)),
            }
            credential
        }
        None => {
            let credential = CredentialId::new();
            if !state.rate_limiter.check(&RateKey::SignIn(raw_id.clone())) {
                return Err(ApiError::new(ErrorCode::RateLimited));
            }
            let solutions = request
                .pow_solutions()
                .ok_or_else(|| ApiError::new(ErrorCode::PowInvalid))?;
            let promotion = state
                .begin_promotion(&original, &passkey)
                .map_err(crate::api::upload::promotion_error)?;
            let params = state
                .trust
                .pow_params(crate::trust::NEW_CREDENTIAL_STANDING);
            let slot = state
                .upload_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| ApiError::new(ErrorCode::Busy))?;
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                looklab_upload::verify(&challenge, 1, &params, &solutions)
            })
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?
            .map_err(|_| ApiError::new(ErrorCode::PowInvalid))?;
            let mut tx = state.db.begin().await?;
            store::insert_credential(
                &mut tx,
                &credential,
                promotion.passkey().cred_id().as_slice(),
                promotion.passkey(),
                promotion.display_handle(),
            )
            .await
            .map_err(crate::api::upload::database_error)?;
            store::insert_session(
                &mut tx,
                &credential,
                &token.hash(),
                public_key.as_bytes(),
                expires_at,
            )
            .await?;
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _ = done_tx.send(promotion.commit(tx).await);
            });
            done_rx
                .await
                .map_err(|_| ApiError::new(ErrorCode::Internal))?
                .map_err(crate::api::upload::database_error)?;
            state.remove_pending_credential(raw_id.as_slice());
            return Ok(credential);
        }
    };
    let mut tx = state.db.begin().await?;
    store::insert_session(
        &mut tx,
        &credential,
        &token.hash(),
        public_key.as_bytes(),
        expires_at,
    )
    .await?;
    tx.commit().await?;
    Ok(credential)
}
