// SPDX-License-Identifier: AGPL-3.0-or-later
use std::collections::{BTreeMap, BTreeSet, HashMap};

use looklab_upload::{
    AttestationHash, BodyId, LookSlug, ManifestHash, ManifestMetadata, MonochromeAuthorization,
    Nonce, RenderClass, SendAttestationReceipt, SendAttestationStatus, SendBatchReceipt,
    SendBatchStatus, SendManifestHash, SendState, SendStatus, SimKey,
};
use serde::Serialize;
use sqlx::{Row, SqliteConnection, SqlitePool};
use webauthn_rs::prelude::Passkey;

use crate::blob::{BlobHash, BlobStore};
use crate::db::now_unix;
use crate::ids::{
    BlobAttemptId, ContributionId, ContributionImageId, CredentialId, DeferredExpiryId, JobId,
    TokenHash, WithdrawalId,
};
use crate::manuals::Manuals;
use crate::trust::{CredentialStanding, Tier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContributionStatus {
    Pending,
    Accepted,
    Quarantined,
    Withdrawn,
}

impl ContributionStatus {
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "accepted" => Some(Self::Accepted),
            "quarantined" => Some(Self::Quarantined),
            "withdrawn" => Some(Self::Withdrawn),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Quarantined => "quarantined",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageStatus {
    Pending,
    Accepted,
    DownWeighted,
    Quarantined,
}

impl ImageStatus {
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "accepted" => Some(Self::Accepted),
            "down_weighted" => Some(Self::DownWeighted),
            "quarantined" => Some(Self::Quarantined),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::DownWeighted => "down_weighted",
            Self::Quarantined => "quarantined",
        }
    }
}

impl core::fmt::Display for ImageStatus {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::DownWeighted => "down-weighted",
            Self::Quarantined => "quarantined",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributionKind {
    Library,
    Rerender,
    Pattern,
    Gradient,
    Chart,
}

impl ContributionKind {
    pub fn from_upload(kind: looklab_upload::ContributionKind) -> Self {
        match kind {
            looklab_upload::ContributionKind::Library => Self::Library,
            looklab_upload::ContributionKind::Rerender => Self::Rerender,
            looklab_upload::ContributionKind::Pattern => Self::Pattern,
            looklab_upload::ContributionKind::Gradient => Self::Gradient,
            looklab_upload::ContributionKind::Chart => Self::Chart,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Rerender => "rerender",
            Self::Pattern => "pattern",
            Self::Gradient => "gradient",
            Self::Chart => "chart",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    ConsistencyScore,
    HardDeleteBlobs,
    NightlyRefit,
    PublishSite,
    LutImport,
    RevertRefit,
    RootContextPrepare,
}

impl JobKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ConsistencyScore => "consistency_score",
            Self::HardDeleteBlobs => "hard_delete_blobs",
            Self::NightlyRefit => "nightly_refit",
            Self::PublishSite => "publish_site",
            Self::LutImport => "lut_import",
            Self::RevertRefit => "revert_refit",
            Self::RootContextPrepare => "root_context_prepare",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
}

impl JobStatus {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentKind {
    Native,
    Recipe,
    Card,
}

impl IntentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Recipe => "recipe",
            Self::Card => "card",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "native" => Some(Self::Native),
            "recipe" => Some(Self::Recipe),
            "card" => Some(Self::Card),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeNonce {
    Ok,
    Unknown,
    Expired,
    Replayed,
}

#[derive(Debug)]
pub struct CredentialRevision(String);

impl CredentialRevision {
    fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub struct StoredCredential {
    pub id: CredentialId,
    pub passkey: Passkey,
    pub revision: CredentialRevision,
}

pub async fn issue_nonce(
    db: &SqlitePool,
    nonce: &Nonce,
    ttl_seconds: i64,
) -> Result<(), sqlx::Error> {
    let now = now_unix();
    sqlx::query("DELETE FROM nonces WHERE expires_at < ?")
        .bind(now - 3600)
        .execute(db)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nonces")
        .fetch_one(db)
        .await?;
    if count >= 10_000 {
        sqlx::query(
            "DELETE FROM nonces WHERE nonce IN
             (SELECT nonce FROM nonces ORDER BY issued_at ASC LIMIT ?)",
        )
        .bind(count - 9_000)
        .execute(db)
        .await?;
    }
    sqlx::query("INSERT INTO nonces (nonce, issued_at, expires_at) VALUES (?, ?, ?)")
        .bind(hex(nonce.as_bytes()))
        .bind(now)
        .bind(now + ttl_seconds)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn consume_nonce(db: &SqlitePool, nonce: &Nonce) -> Result<ConsumeNonce, sqlx::Error> {
    let key = hex(nonce.as_bytes());
    let now = now_unix();
    let affected = sqlx::query(
        "UPDATE nonces SET used_at = ? WHERE nonce = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(now)
    .bind(&key)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected();
    if affected == 1 {
        return Ok(ConsumeNonce::Ok);
    }
    let row: Option<(Option<i64>, i64)> =
        sqlx::query_as("SELECT used_at, expires_at FROM nonces WHERE nonce = ?")
            .bind(&key)
            .fetch_optional(db)
            .await?;
    Ok(match row {
        None => ConsumeNonce::Unknown,
        Some((Some(_), _)) => ConsumeNonce::Replayed,
        Some((None, expires_at)) if expires_at <= now => ConsumeNonce::Expired,
        Some((None, _)) => ConsumeNonce::Unknown,
    })
}

#[derive(Debug, Clone)]
pub struct StoredSend {
    pub manifest_hash: [u8; 32],
    pub credential_id: Vec<u8>,
    pub expires_at: i64,
    pub completed_at: Option<i64>,
    pub withdrawn_at: Option<i64>,
}

pub async fn find_send(db: &SqlitePool, nonce: &Nonce) -> Result<Option<StoredSend>, sqlx::Error> {
    type SendRow = (Vec<u8>, Vec<u8>, i64, Option<i64>, Option<i64>);
    let row: Option<SendRow> = sqlx::query_as(
        "SELECT manifest_hash, credential_id, expires_at, completed_at, withdrawn_at
         FROM send_manifests WHERE nonce = ?",
    )
    .bind(hex(nonce.as_bytes()))
    .fetch_optional(db)
    .await?;
    row.map(|row| {
        let manifest_hash = <[u8; 32]>::try_from(row.0)
            .map_err(|_| sqlx::Error::Protocol("send manifest hash is not 32 bytes".to_owned()))?;
        Ok(StoredSend {
            manifest_hash,
            credential_id: row.1,
            expires_at: row.2,
            completed_at: row.3,
            withdrawn_at: row.4,
        })
    })
    .transpose()
}

/// Only the matching credential and manifest may read a bound send. Serialize
/// the snapshot with writers, including an establishment/receipt at expiry:
/// a read of an old WAL snapshot cannot prove that a send is terminal.
pub async fn send_status(
    db: &SqlitePool,
    nonce: &Nonce,
    manifest_hash: &SendManifestHash,
    credential: &CredentialId,
) -> Result<Option<SendStatus>, sqlx::Error> {
    let key = hex(nonce.as_bytes());
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_unix();
    type SendRow = (Vec<u8>, Vec<u8>, i64, Option<i64>, Option<i64>);
    let row: Option<SendRow> = sqlx::query_as(
        "SELECT manifest_hash, credential_id, expires_at, completed_at, withdrawn_at
         FROM send_manifests WHERE nonce = ?",
    )
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let mut status = SendStatus {
        credential_id: credential.as_str().to_owned(),
        state: SendState::Terminal,
        expires_in_seconds: 0,
        batches: Vec::new(),
        attestations: Vec::new(),
    };
    if let Some((hash, owner, expires, completed, withdrawn)) = row {
        if hash != manifest_hash.as_bytes() || owner != credential.as_str().as_bytes() {
            tx.rollback().await?;
            return Ok(None);
        }
        status.state = if withdrawn.is_some() {
            SendState::Withdrawn
        } else if completed.is_some() || now > expires {
            SendState::Terminal
        } else {
            SendState::Open
        };
        if status.state == SendState::Open {
            status.expires_in_seconds = expires.saturating_sub(now) as u64;
        }
        let batches: Vec<(Vec<u8>, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT batch_manifest_hash, received_at, contribution_id
             FROM send_manifest_batches WHERE send_nonce = ? ORDER BY batch_manifest_hash",
        )
        .bind(&key)
        .fetch_all(&mut *tx)
        .await?;
        for (hash, received_at, contribution_id) in batches {
            let hash = ManifestHash::from_slice(&hash)
                .ok_or_else(|| sqlx::Error::Protocol("invalid stored batch hash".to_owned()))?;
            let receipt = match (received_at, contribution_id) {
                (Some(received_at), Some(contribution_id)) => Some(SendBatchReceipt {
                    contribution_id,
                    received_at,
                }),
                (None, None) => None,
                _ => return Err(sqlx::Error::Protocol("incomplete batch receipt".to_owned())),
            };
            status.batches.push(SendBatchStatus { hash, receipt });
        }
        let attestations: Vec<(Vec<u8>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT attestation_hash, received_at, confirmation_id
             FROM send_manifest_attestations WHERE send_nonce = ? ORDER BY attestation_hash",
        )
        .bind(&key)
        .fetch_all(&mut *tx)
        .await?;
        for (hash, received_at, confirmation_id) in attestations {
            let hash = AttestationHash::from_slice(&hash).ok_or_else(|| {
                sqlx::Error::Protocol("invalid stored attestation hash".to_owned())
            })?;
            let receipt = match (received_at, confirmation_id) {
                (Some(received_at), Some(confirmation_id)) => Some(SendAttestationReceipt {
                    confirmation_id,
                    received_at,
                }),
                (None, None) => None,
                _ => {
                    return Err(sqlx::Error::Protocol(
                        "incomplete attestation receipt".to_owned(),
                    ));
                }
            };
            status
                .attestations
                .push(SendAttestationStatus { hash, receipt });
        }
    } else {
        let expires: Option<i64> = sqlx::query_scalar(
            "SELECT expires_at FROM nonces
             WHERE nonce = ? AND used_at IS NULL AND expires_at > ?",
        )
        .bind(&key)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(expires) = expires {
            status.state = SendState::Open;
            status.expires_in_seconds = expires.saturating_sub(now) as u64;
        }
    }
    tx.commit().await?;
    Ok(Some(status))
}

/// `None` when the send instance does not list the batch, otherwise whether it
/// already arrived.
pub async fn find_send_batch(
    db: &SqlitePool,
    nonce: &Nonce,
    batch: &[u8; 32],
) -> Result<Option<Option<i64>>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT received_at FROM send_manifest_batches
         WHERE send_nonce = ? AND batch_manifest_hash = ?",
    )
    .bind(hex(nonce.as_bytes()))
    .bind(batch.as_slice())
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| row.0))
}

/// `None` when the send does not list the attestation, otherwise whether it
/// already arrived.
pub async fn find_send_attestation(
    db: &SqlitePool,
    nonce: &Nonce,
    attestation: &[u8; 32],
) -> Result<Option<Option<i64>>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT received_at FROM send_manifest_attestations
         WHERE send_nonce = ? AND attestation_hash = ?",
    )
    .bind(hex(nonce.as_bytes()))
    .bind(attestation.as_slice())
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| row.0))
}

/// Moves one attestation from pending to received and completes the send once
/// every declared batch and attestation has arrived. Exactly one caller can win.
pub async fn mark_send_attestation_received(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    nonce: &Nonce,
    attestation: &[u8; 32],
    confirmation: i64,
) -> Result<bool, sqlx::Error> {
    let key = hex(nonce.as_bytes());
    let now = now_unix();
    let affected = sqlx::query(
        "UPDATE send_manifest_attestations SET received_at = ?, confirmation_id = ?
         WHERE send_nonce = ? AND attestation_hash = ? AND received_at IS NULL
           AND EXISTS (SELECT 1 FROM send_manifests
                       WHERE nonce = ? AND withdrawn_at IS NULL AND expires_at >= ?)",
    )
    .bind(now)
    .bind(confirmation)
    .bind(&key)
    .bind(attestation.as_slice())
    .bind(&key)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if affected != 1 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE send_manifests SET completed_at = ?
         WHERE nonce = ? AND completed_at IS NULL
           AND received_count >= batch_count
           AND NOT EXISTS (SELECT 1 FROM send_manifest_attestations
                           WHERE send_nonce = ? AND received_at IS NULL)",
    )
    .bind(now)
    .bind(&key)
    .bind(&key)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

pub struct NewSend<'a> {
    pub manifest_hash: &'a [u8; 32],
    pub nonce: &'a Nonce,
    pub credential_id: &'a [u8],
    pub token_hash: &'a [u8; 32],
    pub batch_hashes: &'a [[u8; 32]],
    pub attestation_hashes: &'a [[u8; 32]],
}

pub enum EstablishSend {
    Established,
    Existing(StoredSend),
    Unknown,
    Expired,
    Replayed,
}

/// Consumes the nonce and inserts the send binding in one transaction. A
/// competing request sees the winning row as [`EstablishSend::Existing`].
pub async fn establish_send(
    db: &SqlitePool,
    send: &NewSend<'_>,
) -> Result<EstablishSend, sqlx::Error> {
    let key = hex(send.nonce.as_bytes());
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_unix();
    let affected = sqlx::query(
        "UPDATE nonces SET used_at = ? WHERE nonce = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(now)
    .bind(&key)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if affected == 1 {
        let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM nonces WHERE nonce = ?")
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO send_manifests
             (nonce, manifest_hash, credential_id, token_hash, batch_count, received_count,
              created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, 0, ?, ?)",
        )
        .bind(&key)
        .bind(send.manifest_hash.as_slice())
        .bind(send.credential_id)
        .bind(send.token_hash.as_slice())
        .bind(i64::try_from(send.batch_hashes.len()).unwrap_or(i64::MAX))
        .bind(now)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        for hash in send.batch_hashes {
            sqlx::query(
                "INSERT INTO send_manifest_batches (send_nonce, batch_manifest_hash)
                 VALUES (?, ?)",
            )
            .bind(&key)
            .bind(hash.as_slice())
            .execute(&mut *tx)
            .await?;
        }
        for hash in send.attestation_hashes {
            sqlx::query(
                "INSERT INTO send_manifest_attestations (send_nonce, attestation_hash)
                 VALUES (?, ?)",
            )
            .bind(&key)
            .bind(hash.as_slice())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        return Ok(EstablishSend::Established);
    }
    tx.rollback().await?;
    let row: Option<(Option<i64>, i64)> =
        sqlx::query_as("SELECT used_at, expires_at FROM nonces WHERE nonce = ?")
            .bind(&key)
            .fetch_optional(db)
            .await?;
    Ok(match row {
        None => EstablishSend::Unknown,
        Some((Some(_), _)) => match find_send(db, send.nonce).await? {
            Some(existing) => EstablishSend::Existing(existing),
            None => EstablishSend::Replayed,
        },
        Some((None, expires_at)) if expires_at <= now => EstablishSend::Expired,
        Some((None, _)) => EstablishSend::Unknown,
    })
}

/// Moves one batch from pending to received if the send is still open and
/// unexpired; exactly one caller can win.
pub async fn mark_send_batch_received(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    nonce: &Nonce,
    batch: &[u8; 32],
    contribution: &ContributionId,
) -> Result<bool, sqlx::Error> {
    let key = hex(nonce.as_bytes());
    let now = now_unix();
    let affected = sqlx::query(
        "UPDATE send_manifest_batches SET received_at = ?, contribution_id = ?
         WHERE send_nonce = ? AND batch_manifest_hash = ? AND received_at IS NULL
           AND EXISTS (SELECT 1 FROM send_manifests
                       WHERE nonce = ? AND completed_at IS NULL AND withdrawn_at IS NULL
                         AND expires_at >= ?)",
    )
    .bind(now)
    .bind(contribution.as_str())
    .bind(&key)
    .bind(batch.as_slice())
    .bind(&key)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

pub async fn increment_send_received(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    nonce: &Nonce,
) -> Result<(), sqlx::Error> {
    let key = hex(nonce.as_bytes());
    sqlx::query(
        "UPDATE send_manifests
         SET received_count = received_count + 1,
             completed_at = CASE WHEN received_count + 1 >= batch_count
                                  AND NOT EXISTS (SELECT 1 FROM send_manifest_attestations
                                                  WHERE send_nonce = ? AND received_at IS NULL)
                                 THEN ? ELSE completed_at END
         WHERE nonce = ?",
    )
    .bind(&key)
    .bind(now_unix())
    .bind(&key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn find_credential(
    db: &SqlitePool,
    raw_id: &[u8],
) -> Result<Option<StoredCredential>, CredentialLoadError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT id, webauthn_credential FROM credentials
         WHERE credential_id = ? AND status = 'active'",
    )
    .bind(raw_id)
    .fetch_optional(db)
    .await
    .map_err(CredentialLoadError::Database)?;
    let Some((id, passkey_json)) = row else {
        return Ok(None);
    };
    let passkey: Passkey =
        serde_json::from_str(&passkey_json).map_err(|_| CredentialLoadError::Corrupt)?;
    Ok(Some(StoredCredential {
        id: CredentialId::try_from(id).map_err(|_| CredentialLoadError::Corrupt)?,
        passkey,
        revision: CredentialRevision(passkey_json),
    }))
}

pub async fn credential_standing(
    db: &SqlitePool,
    credential: &CredentialId,
) -> Result<Option<CredentialStanding>, sqlx::Error> {
    let row: Option<(String, f64)> = sqlx::query_as(
        "SELECT tier, reputation FROM credentials WHERE id = ? AND status = 'active'",
    )
    .bind(credential.as_str())
    .fetch_optional(db)
    .await?;
    row.map(|(tier, reputation)| {
        Ok(CredentialStanding {
            tier: Tier::from_db(&tier)
                .ok_or_else(|| sqlx::Error::Protocol("credential tier is unknown".to_owned()))?,
            reputation,
        })
    })
    .transpose()
}

pub async fn credential_exists(db: &SqlitePool, raw_id: &[u8]) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials WHERE credential_id = ?")
        .bind(raw_id)
        .fetch_one(db)
        .await?;
    Ok(count > 0)
}

pub async fn intake_blocked(
    db: &SqlitePool,
    credential: &CredentialId,
) -> Result<bool, sqlx::Error> {
    let mut conn = db.acquire().await?;
    intake_blocked_conn(&mut conn, credential).await
}

pub async fn intake_blocked_conn(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM credential_intake_blocks WHERE credential_id = ?1)
             OR EXISTS(SELECT 1 FROM credential_evidence_exclusions WHERE credential_id = ?1)",
    )
    .bind(credential.as_str())
    .fetch_one(conn)
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialLoadError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("stored credential is not readable")]
    Corrupt,
}

/// A browser session row, including revoked and expired rows so the caller can
/// tell a revoked session from an expired one.
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub credential: CredentialId,
    pub issued_at: i64,
    pub expires_at: i64,
    pub last_used_at: Option<i64>,
    pub public_key: Option<Vec<u8>>,
    pub revoked_at: Option<i64>,
}

pub async fn session_for_token(
    db: &SqlitePool,
    token_hash: &TokenHash,
) -> Result<Option<SessionRow>, sqlx::Error> {
    type Row = (String, i64, i64, Option<i64>, Option<Vec<u8>>, Option<i64>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT credential_id, issued_at, expires_at, last_used_at, session_public_key,
                revoked_at
         FROM sessions WHERE token_hash = ?",
    )
    .bind(token_hash.as_bytes().as_slice())
    .fetch_optional(db)
    .await?;
    row.map(|row| {
        Ok(SessionRow {
            credential: CredentialId::try_from(row.0)
                .map_err(|_| sqlx::Error::Protocol("credential id is not a UUID".to_owned()))?,
            issued_at: row.1,
            expires_at: row.2,
            last_used_at: row.3,
            public_key: row.4,
            revoked_at: row.5,
        })
    })
    .transpose()
}

pub async fn revoke_sessions(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    credential_id: &CredentialId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE sessions SET revoked_at = ? WHERE credential_id = ? AND revoked_at IS NULL",
    )
    .bind(now_unix())
    .bind(credential_id.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn revoke_session(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    token_hash: &TokenHash,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE sessions SET revoked_at = ? WHERE token_hash = ? AND revoked_at IS NULL")
        .bind(now_unix())
        .bind(token_hash.as_bytes().as_slice())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn touch_session(
    db: &SqlitePool,
    token_hash: &TokenHash,
    expires_at: i64,
    last_used_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE sessions SET expires_at = ?, last_used_at = ? WHERE token_hash = ?")
        .bind(expires_at)
        .bind(last_used_at)
        .bind(token_hash.as_bytes().as_slice())
        .execute(db)
        .await?;
    Ok(())
}

pub async fn insert_session(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    credential_id: &CredentialId,
    token_hash: &TokenHash,
    public_key: &[u8; 65],
    expires_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sessions
         (token_hash, credential_id, issued_at, expires_at, last_used_at, session_public_key)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(token_hash.as_bytes().as_slice())
    .bind(credential_id.as_str())
    .bind(now_unix())
    .bind(expires_at)
    .bind(now_unix())
    .bind(public_key.as_slice())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn enqueue_consistency_score(
    tx: &mut SqliteConnection,
    contribution_id: &ContributionId,
) -> Result<JobId, sqlx::Error> {
    #[derive(Serialize)]
    struct Payload<'a> {
        contribution_id: &'a ContributionId,
    }
    let payload = serde_json::to_string(&Payload { contribution_id })
        .map_err(|_| sqlx::Error::Protocol("job payload does not serialize".to_owned()))?;
    enqueue_job(tx, JobKind::ConsistencyScore, &payload, now_unix()).await
}

pub async fn insert_credential(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &CredentialId,
    raw_id: &[u8],
    passkey: &Passkey,
    display_handle: Option<&str>,
) -> Result<(), sqlx::Error> {
    let passkey_json = serde_json::to_string(passkey)
        .map_err(|_| sqlx::Error::Protocol("passkey does not serialize".to_owned()))?;
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, display_handle, tier, roles, reputation, created_at, status)
         VALUES (?, ?, ?, ?, ?, '[]', ?, ?, 'active')",
    )
    .bind(id.as_str())
    .bind(raw_id)
    .bind(passkey_json)
    .bind(display_handle)
    .bind(crate::trust::NEW_CREDENTIAL_STANDING.tier.as_str())
    .bind(crate::trust::NEW_CREDENTIAL_STANDING.reputation)
    .bind(now_unix())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialUpdate {
    Applied,
    Stale,
}

/// Replaces the state `original` was verified against; `Stale` means another
/// assertion changed it first.
pub async fn update_credential_passkey(
    db: &SqlitePool,
    credential_id: &CredentialId,
    passkey: &Passkey,
    revision: &CredentialRevision,
) -> Result<CredentialUpdate, sqlx::Error> {
    let passkey_json = serde_json::to_string(passkey)
        .map_err(|_| sqlx::Error::Protocol("passkey does not serialize".to_owned()))?;
    let updated = sqlx::query(
        "UPDATE credentials SET webauthn_credential = ?
         WHERE id = ? AND webauthn_credential = ?",
    )
    .bind(passkey_json)
    .bind(credential_id.as_str())
    .bind(revision.as_str())
    .execute(db)
    .await?
    .rows_affected();
    Ok(if updated == 1 {
        CredentialUpdate::Applied
    } else {
        CredentialUpdate::Stale
    })
}

pub struct NewImage {
    pub samples_hash: [u8; 32],
    pub n_samples: i64,
    pub meta_json: String,
    pub rerender_group: Option<String>,
    /// `(control key, source)` JSON ([docs/03 §1]).
    pub setting_source: String,
    pub render_class: RenderClass,
    pub native_sim: Option<looklab_upload::SimKey>,
    pub family: Option<looklab_schema::LookId>,
    pub mono_filter: Option<looklab_schema::MonoFilter>,
    pub status: ImageStatus,
    pub status_reason: Option<String>,
}

pub struct NewContribution {
    pub id: ContributionId,
    pub credential_id: CredentialId,
    pub manifest_hash: [u8; 32],
    pub send_nonce: Nonce,
    pub session_token_hash: [u8; 32],
    pub pow: String,
    pub kind: ContributionKind,
    pub serial_hmac: Option<[u8; 32]>,
    pub intent: IntentKind,
    pub target_look: Option<String>,
    pub card: Option<String>,
    pub body_id: String,
    pub firmware_version: String,
    pub sim_key: String,
    pub settings_json: String,
    pub normalized_settings: looklab_upload::ControlSettings,
    pub community_snapshot_version: looklab_upload::CommunitySnapshotVersion,
    pub schema_snapshot_version: Option<looklab_upload::CommunitySnapshotVersion>,
    pub render_class: RenderClass,
    pub monochrome_authorization: Option<MonochromeAuthorization>,
    pub deferred_until: Option<i64>,
    pub status: ContributionStatus,
    pub images: Vec<NewImage>,
}

pub async fn insert_contribution(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    contribution: &NewContribution,
) -> Result<(), sqlx::Error> {
    let identity_before = crate::model_events::prepare_serial_link(
        tx,
        &contribution.credential_id,
        contribution
            .serial_hmac
            .as_ref()
            .map(|hmac| hmac.as_slice()),
    )
    .await?;
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, send_nonce, session_token_hash, pow, kind,
          serial_hmac, intent, target_look_id, card, body_id, firmware_version, sim_key, settings,
          normalized_settings, community_snapshot_version, schema_snapshot_version, render_class,
          monochrome_authorization, deferred_until, status, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(contribution.id.as_str())
    .bind(contribution.credential_id.as_str())
    .bind(contribution.manifest_hash.as_slice())
    .bind(hex(contribution.send_nonce.as_bytes()))
    .bind(contribution.session_token_hash.as_slice())
    .bind(&contribution.pow)
    .bind(contribution.kind.as_str())
    .bind(contribution.serial_hmac.map(|hmac| hmac.to_vec()))
    .bind(contribution.intent.as_str())
    .bind(contribution.target_look.as_deref())
    .bind(contribution.card.as_deref())
    .bind(&contribution.body_id)
    .bind(&contribution.firmware_version)
    .bind(&contribution.sim_key)
    .bind(&contribution.settings_json)
    .bind(
        serde_json::to_string(&contribution.normalized_settings)
            .map_err(|_| sqlx::Error::Protocol("settings do not serialize".to_owned()))?,
    )
    .bind(i64::try_from(contribution.community_snapshot_version.get()).unwrap_or(i64::MAX))
    .bind(
        contribution
            .schema_snapshot_version
            .map(|version| i64::try_from(version.get()).unwrap_or(i64::MAX)),
    )
    .bind(render_class_str(contribution.render_class))
    .bind(contribution.monochrome_authorization.map(authorization_str))
    .bind(contribution.deferred_until)
    .bind(contribution.status.as_str())
    .bind(now_unix())
    .execute(&mut **tx)
    .await?;

    for image in &contribution.images {
        sqlx::query(
            "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
             ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
        )
        .bind(image.samples_hash.as_slice())
        .execute(&mut **tx)
        .await?;
        let id = ContributionImageId::new();
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, setting_source,
              render_class, native_sim, family, mono_filter, status, status_reason)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.as_str())
        .bind(contribution.id.as_str())
        .bind(image.samples_hash.as_slice())
        .bind(image.n_samples)
        .bind(&image.meta_json)
        .bind(image.rerender_group.as_deref())
        .bind(&image.setting_source)
        .bind(render_class_str(image.render_class))
        .bind(
            image
                .native_sim
                .as_ref()
                .map(looklab_upload::SimKey::as_str),
        )
        .bind(image.family.as_ref().map(looklab_schema::LookId::as_str))
        .bind(image.mono_filter.map(mono_filter_str))
        .bind(image.status.as_str())
        .bind(image.status_reason.as_deref())
        .execute(&mut **tx)
        .await?;
    }
    crate::model_events::finish_identity_link(tx, identity_before, now_unix()).await?;
    if let Some(due_at) = contribution.deferred_until {
        schedule_deferred_expiry(tx, &contribution.id, due_at).await?;
    }
    Ok(())
}

/// Quarantines stored images whose metadata now classifies as excluded.
pub async fn quarantine_excluded_images(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT i.id, i.contribution_id, i.meta FROM contribution_images i
         JOIN contributions c ON c.id = i.contribution_id
         WHERE i.status != 'quarantined' AND c.status != 'withdrawn'",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut changed = BTreeMap::<ContributionId, Vec<ContributionImageId>>::new();
    for (id, contribution, meta) in rows {
        let Ok(metadata) = serde_json::from_str::<ManifestMetadata>(&meta) else {
            continue;
        };
        let Some(reason) = crate::intake::Disposition::of(&metadata).reason() else {
            continue;
        };
        let id = ContributionImageId::try_from(id)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let contribution = ContributionId::try_from(contribution)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        sqlx::query(
            "UPDATE contribution_images SET status = 'quarantined', status_reason = ?
             WHERE id = ? AND status != 'quarantined'",
        )
        .bind(reason)
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        changed.entry(contribution).or_default().push(id);
    }
    let mut changes = Vec::with_capacity(changed.len());
    for (contribution, images) in changed {
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM contribution_images
             WHERE contribution_id = ? AND status != 'quarantined'",
        )
        .bind(contribution.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if remaining == 0 {
            sqlx::query(
                "UPDATE contributions SET status = 'quarantined'
                 WHERE id = ? AND status != 'withdrawn'",
            )
            .bind(contribution.as_str())
            .execute(&mut *tx)
            .await?;
        }
        changes.push(crate::model_events::ExcludedReceiptImages {
            contribution,
            images,
            exhausted: remaining == 0,
        });
    }
    crate::model_events::excluded_images(&mut tx, changes, now_unix()).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn schedule_deferred_expiry(
    tx: &mut SqliteConnection,
    contribution_id: &ContributionId,
    due_at: i64,
) -> Result<(), sqlx::Error> {
    let expiry_id = DeferredExpiryId::new();
    sqlx::query(
        "INSERT INTO deferred_expiries (id, contribution_id, due_at, status)
         VALUES (?, ?, ?, 'pending')",
    )
    .bind(expiry_id.as_str())
    .bind(contribution_id.as_str())
    .bind(due_at)
    .execute(&mut *tx)
    .await?;
    let payload = serde_json::to_string(&BlobDeletionPayload { contribution_id })
        .map_err(|_| sqlx::Error::Protocol("job payload does not serialize".to_owned()))?;
    enqueue_job(tx, JobKind::HardDeleteBlobs, &payload, due_at).await?;
    Ok(())
}

pub(crate) fn render_class_from_db(value: &str) -> Option<RenderClass> {
    match value {
        "colour" => Some(RenderClass::Colour),
        "monochrome" => Some(RenderClass::Monochrome),
        _ => None,
    }
}

pub(crate) fn render_class_str(class: RenderClass) -> &'static str {
    match class {
        RenderClass::Colour => "colour",
        RenderClass::Monochrome => "monochrome",
    }
}

fn authorization_str(authorization: MonochromeAuthorization) -> &'static str {
    match authorization {
        MonochromeAuthorization::ModelDevelopment180Days => "model_development_180_days",
    }
}

pub(crate) fn mono_filter_str(filter: looklab_schema::MonoFilter) -> &'static str {
    match filter {
        looklab_schema::MonoFilter::None => "none",
        looklab_schema::MonoFilter::Yellow => "yellow",
        looklab_schema::MonoFilter::Red => "red",
        looklab_schema::MonoFilter::Green => "green",
    }
}

/// Uploads past this age are rejected and swept instead of published.
pub const STAGED_TTL_SECONDS: i64 = 600;

/// Commits the hashes this attempt will write, before any file is created.
pub async fn stage_blobs(
    db: &SqlitePool,
    attempt: &BlobAttemptId,
    hashes: &[[u8; 32]],
    expires_at: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_unix();
    for hash in hashes {
        sqlx::query(
            "INSERT INTO blob_staging (attempt_id, hash, staged_at, expires_at)
             VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(attempt.as_str())
        .bind(hash.as_slice())
        .bind(now)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// True when every hash this attempt staged is still inside its lifetime.
pub async fn reservation_live(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &BlobAttemptId,
    expected: usize,
) -> Result<bool, sqlx::Error> {
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blob_staging WHERE attempt_id = ? AND expires_at > ?",
    )
    .bind(attempt.as_str())
    .bind(now_unix())
    .fetch_one(&mut **tx)
    .await?;
    Ok(usize::try_from(live).ok() == Some(expected))
}

/// Deletes the attempt's reservations in the caller's transaction.
pub async fn clear_staged(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &BlobAttemptId,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM blob_staging WHERE attempt_id = ?")
        .bind(attempt.as_str())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Drops the attempt's reservation and unlinks files no other record names.
pub async fn discard_staged(
    db: &SqlitePool,
    blobs: &dyn BlobStore,
    attempt: &BlobAttemptId,
    hashes: &[[u8; 32]],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    clear_staged(&mut tx, attempt).await?;
    for hash in hashes.iter().collect::<BTreeSet<_>>() {
        if blob_referenced(&mut tx, hash).await? {
            continue;
        }
        blobs
            .delete(BlobHash::from_bytes(*hash))
            .map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))?;
    }
    tx.commit().await
}

/// Expires the attempt's reservation; the worker sweep removes its files.
pub async fn abandon_staged(db: &SqlitePool, attempt: &BlobAttemptId) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE blob_staging SET expires_at = 0 WHERE attempt_id = ?")
        .bind(attempt.as_str())
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn blob_referenced(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    hash: &[u8; 32],
) -> Result<bool, sqlx::Error> {
    let referenced: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM blob_references WHERE hash = ?)")
            .bind(hex(hash))
            .fetch_one(&mut **tx)
            .await?;
    Ok(referenced != 0)
}

#[derive(Serialize)]
struct BlobDeletionPayload<'a> {
    contribution_id: &'a ContributionId,
}

pub async fn enqueue_job(
    conn: &mut SqliteConnection,
    kind: JobKind,
    payload: &str,
    run_after: i64,
) -> Result<JobId, sqlx::Error> {
    let id = JobId::new();
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
         VALUES (?, ?, ?, 'queued', 0, ?, ?)",
    )
    .bind(id.as_str())
    .bind(kind.as_str())
    .bind(payload)
    .bind(run_after)
    .bind(now_unix())
    .execute(conn)
    .await?;
    Ok(id)
}

/// The durable active community snapshot identity.
pub async fn active_snapshot_identity(
    db: &SqlitePool,
) -> Result<Option<(u64, String)>, sqlx::Error> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT version, content_hash FROM community_snapshot_activation WHERE id = 1",
    )
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|(version, hash)| u64::try_from(version).ok().map(|version| (version, hash))))
}

/// Persists the request while a publisher is queued or running; a running one
/// enqueues its successor when it completes.
pub async fn request_publication(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    let now = now_unix();
    sqlx::query("UPDATE publication SET generation = generation + 1 WHERE id = 1")
        .execute(&mut *conn)
        .await?;
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE kind = ? AND status IN ('queued', 'running')",
    )
    .bind(JobKind::PublishSite.as_str())
    .fetch_one(&mut *conn)
    .await?;
    if pending == 0 {
        enqueue_job(conn, JobKind::PublishSite, "{}", now).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct ScopedUse {
    pub report: looklab_schema::ModelReportId,
    pub fit: looklab_schema::FamilyTargetId,
    pub capability: looklab_schema::QualificationCapability,
    pub outcome: looklab_schema::AssessmentOutcome,
    pub selection: Option<looklab_schema::SelectionScope>,
    pub applicability: looklab_schema::Applicability,
}

#[derive(Debug, Serialize)]
pub struct ImageFeed {
    pub id: ContributionImageId,
    pub status: ImageStatus,
    pub reason: Option<String>,
    pub rms_de: Option<f64>,
    #[serde(default)]
    pub uses: Vec<ScopedUse>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ContributionWait {
    SettingsMapping,
    DynamicRangePriority,
    InputTransform { source: &'static str },
    NumericalProgress { message: &'static str },
}

#[derive(Debug, Serialize)]
pub struct ContributionFeed {
    pub id: ContributionId,
    pub status: ContributionStatus,
    pub render_class: RenderClass,
    pub deferred_until: Option<i64>,
    pub created_at: i64,
    pub body_id: BodyId,
    pub intent: IntentKind,
    pub target_look: Option<LookSlug>,
    pub sim_key: Option<SimKey>,
    pub new_camera: bool,
    pub body_rejected: bool,
    /// The firmware lies outside every recorded range and an open range update covers it
    /// (docs/07).
    pub firmware_provisional: bool,
    pub waiting: Option<ContributionWait>,
    pub images: Vec<ImageFeed>,
    #[serde(default)]
    pub uses: Vec<ScopedUse>,
    pub fit_sample_notices: Vec<looklab_schema::FitSampleNotice>,
    pub pinned_capture_notices: Vec<looklab_schema::PinnedCaptureNotice>,
    #[serde(skip)]
    send_nonce: Option<Nonce>,
}

/// A send groups by its signed nonce; records received before sends were
/// grouped have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    Send,
    Activity,
}

#[derive(Debug, Serialize)]
pub struct ActivityFeed {
    pub source: ActivitySource,
    pub created_at: i64,
    pub contributions: Vec<ContributionFeed>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ActivityKey {
    Send(Nonce),
    Activity { day: i64, body: BodyId },
}
fn feedback_sim(value: String) -> Result<Option<SimKey>, sqlx::Error> {
    let key = SimKey::try_from(value)
        .map_err(|_| sqlx::Error::Protocol("contribution sim key is invalid".to_owned()))?;
    Ok(match looklab_upload::SimSelection::from_wire(&key) {
        looklab_upload::SimSelection::Resolved(_) => Some(key),
        looklab_upload::SimSelection::Unresolved => None,
    })
}

fn stored_send_nonce(value: &str) -> Result<Nonce, sqlx::Error> {
    let invalid = || sqlx::Error::Protocol("stored send nonce is invalid".to_owned());
    if value.len() != 64 {
        return Err(invalid());
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let pair = value.get(index * 2..index * 2 + 2).ok_or_else(invalid)?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| invalid())?;
    }
    Ok(Nonce::from_bytes(bytes))
}

#[derive(sqlx::FromRow)]
struct FeedRow {
    contribution_id: String,
    contribution_status: String,
    render_class: String,
    deferred_until: Option<i64>,
    created_at: i64,
    send_nonce: Option<String>,
    body_id: String,
    intent: String,
    target_look_id: Option<String>,
    sim_key: String,
    firmware_version: String,
    new_camera: bool,
    body_rejected: bool,
    missing_transform: bool,
    waiting_settings: bool,
    numerical_blocker: Option<String>,
    image_id: Option<String>,
    image_status: Option<String>,
    reason: Option<String>,
    rms_de: Option<f64>,
    pending_priority: bool,
}

/// `(body, firmware version)` pairs an open `epoch_range` proposal covers (docs/03, epoch map).
async fn open_provisional_firmware(
    db: &SqlitePool,
) -> Result<std::collections::BTreeSet<(String, looklab_schema::FirmwareVersion)>, sqlx::Error> {
    let open: Vec<(String, String)> = sqlx::query_as(
        "SELECT payload, evidence FROM proposals
         WHERE type = 'epoch_range' AND status IN ('pending', 'needs_info')",
    )
    .fetch_all(db)
    .await?;
    let corrupt = || sqlx::Error::Protocol("an epoch range proposal is invalid".to_owned());
    let mut covered = std::collections::BTreeSet::new();
    for (payload, evidence) in open {
        let Ok(looklab_schema::ValidatedPayload::EpochRange(range)) =
            looklab_schema::validate_proposal(looklab_schema::ProposalKind::EpochRange, &payload)
        else {
            return Err(corrupt());
        };
        let items: Vec<looklab_schema::Evidence> =
            serde_json::from_str(&evidence).map_err(|_| corrupt())?;
        covered.extend(
            crate::admin::provisional_versions(&items)
                .iter()
                .map(|version| (range.body.as_str().to_owned(), version.clone())),
        );
    }
    Ok(covered)
}

pub async fn status_feed(
    db: &SqlitePool,
    credential_id: &CredentialId,
) -> Result<Vec<ActivityFeed>, sqlx::Error> {
    let rows: Vec<FeedRow> = sqlx::query_as(
        "SELECT c.id AS contribution_id, c.status AS contribution_status,
                c.render_class, c.deferred_until, c.created_at, c.send_nonce,
                c.body_id, c.intent, c.target_look_id, c.sim_key, c.firmware_version,
                EXISTS (SELECT 1 FROM body_first_uploads f WHERE f.contribution_id = c.id)
                    AS new_camera,
                COALESCE(p.status = 'rejected', 0) AS body_rejected,
                CASE WHEN a.seq IS NOT NULL AND json_extract(a.payload, '$.transform') IS NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM published_input_transforms t WHERE t.body = c.body_id
                    ) THEN 1 ELSE 0 END AS missing_transform,
                EXISTS (SELECT 1 FROM unmapped_contributions w WHERE w.contribution_id = c.id AND w.waiting = 1) AS waiting_settings,
                EXISTS (SELECT 1 FROM contribution_images pi WHERE pi.contribution_id = c.id
                        AND json_type(pi.meta, '$.dynamic_range_priority') = 'object') AS pending_priority,
                (SELECT b.kind FROM model_numerical_blockers b
                 JOIN model_subjects s ON s.key = b.subject_key
                 LEFT JOIN model_calibration_schedule cs ON b.kind = 'calibration' AND cs.scope = b.scope
                 WHERE s.body = c.body_id AND s.native_sim = c.sim_key
                   AND (b.kind = 'family' OR cs.active = 1)
                 ORDER BY b.kind LIMIT 1) AS numerical_blocker,
                i.id AS image_id, i.status AS image_status, i.status_reason AS reason,
                i.rms_de
         FROM contributions c
         LEFT JOIN audit_log a ON a.type = 'body_auto_registered'
              AND json_extract(a.payload, '$.body') = c.body_id
         LEFT JOIN proposals p ON p.id = json_extract(a.payload, '$.proposal')
         LEFT JOIN contribution_images i ON i.contribution_id = c.id
         WHERE c.credential_id = ?
         ORDER BY c.created_at DESC, c.id, i.id",
    )
    .bind(credential_id.as_str())
    .fetch_all(db)
    .await?;
    let provisional = open_provisional_firmware(db).await?;
    let mut contributions: Vec<ContributionFeed> = Vec::new();
    for row in rows {
        let id = ContributionId::try_from(row.contribution_id)
            .map_err(|_| sqlx::Error::Protocol("contribution id is not a UUID".to_owned()))?;
        let entry = match contributions.last_mut() {
            Some(entry) if entry.id == id => entry,
            _ => {
                let status =
                    ContributionStatus::from_db(&row.contribution_status).ok_or_else(|| {
                        sqlx::Error::Protocol("unknown contribution status".to_owned())
                    })?;
                let status = if row.waiting_settings && !row.body_rejected {
                    ContributionStatus::Pending
                } else {
                    status
                };
                let render_class = render_class_from_db(&row.render_class)
                    .ok_or_else(|| sqlx::Error::Protocol("unknown render class".to_owned()))?;
                contributions.push(ContributionFeed {
                    id,
                    status,
                    render_class,
                    deferred_until: row.deferred_until,
                    created_at: row.created_at,
                    body_id: BodyId::try_from(row.body_id.clone()).map_err(|_| {
                        sqlx::Error::Protocol("contribution body id is invalid".to_owned())
                    })?,
                    intent: IntentKind::from_db(&row.intent).ok_or_else(|| {
                        sqlx::Error::Protocol("unknown contribution intent".to_owned())
                    })?,
                    target_look: row
                        .target_look_id
                        .map(LookSlug::try_from)
                        .transpose()
                        .map_err(|_| {
                            sqlx::Error::Protocol("contribution target look is invalid".to_owned())
                        })?,
                    sim_key: feedback_sim(row.sim_key)?,
                    new_camera: row.new_camera,
                    body_rejected: row.body_rejected,
                    firmware_provisional: row
                        .firmware_version
                        .parse::<looklab_schema::FirmwareVersion>()
                        .is_ok_and(|version| {
                            provisional.contains(&(row.body_id.clone(), version))
                        }),
                    waiting: if row.pending_priority
                        && status == ContributionStatus::Quarantined
                        && row.deferred_until.is_some()
                        && !row.body_rejected
                    {
                        Some(ContributionWait::DynamicRangePriority)
                    } else if row.waiting_settings && !row.body_rejected {
                        Some(ContributionWait::SettingsMapping)
                    } else {
                        (row.missing_transform
                            && !row.body_rejected
                            && render_class == RenderClass::Colour
                            && matches!(status, ContributionStatus::Pending | ContributionStatus::Accepted))
                        .then_some(ContributionWait::InputTransform {
                            source: "a usable A/D65 matrix from the pinned rawler camera database or an installed camera transform",
                        })
                        .or_else(|| {
                            if row.body_rejected || !matches!(status, ContributionStatus::Accepted) {
                                return None;
                            }
                            row.numerical_blocker.as_deref()
                                .and_then(crate::model_store::NumericalBlocker::from_db)
                                .map(|_| ContributionWait::NumericalProgress {
                                    message: "Your upload is accepted and stored. The family's update is waiting on a numerical issue a moderator can see. This is not an error on your side.",
                                })
                        })
                    },
                    images: Vec::new(),
                    uses: Vec::new(),
                    fit_sample_notices: Vec::new(),
                    pinned_capture_notices: Vec::new(),
                    send_nonce: row
                        .send_nonce
                        .as_deref()
                        .map(stored_send_nonce)
                        .transpose()?,
                });
                contributions.last_mut().expect("just pushed")
            }
        };
        if let (Some(image_id), Some(image_status)) = (row.image_id, row.image_status) {
            entry.images.push(ImageFeed {
                id: ContributionImageId::try_from(image_id).map_err(|_| {
                    sqlx::Error::Protocol("contribution image id is not a UUID".to_owned())
                })?,
                status: if matches!(entry.waiting, Some(ContributionWait::SettingsMapping)) {
                    ImageStatus::Pending
                } else {
                    ImageStatus::from_db(&image_status)
                        .ok_or_else(|| sqlx::Error::Protocol("unknown image status".to_owned()))?
                },
                reason: row.reason,
                rms_de: row.rms_de,
                uses: Vec::new(),
            });
        }
    }

    for contribution in &mut contributions {
        let target = looklab_schema::ContributionRef::new(contribution.id.as_str())
            .map_err(|_| sqlx::Error::Protocol("contribution id is invalid".to_owned()))?;
        contribution.uses = scoped_uses(db, ScopedTarget::Contribution(&target)).await?;
        contribution.fit_sample_notices =
            crate::model_store::realization_fit_notices(db, Some(&target))
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        if contribution.status == ContributionStatus::Accepted {
            contribution.pinned_capture_notices =
                crate::model_store::pinned_capture_notices(db, Some(&target))
                    .await
                    .map_err(|error| sqlx::Error::Protocol(error.to_string()))?
                    .into_iter()
                    .filter(|notice| {
                        notice.completed
                            && (notice.waiting.is_some()
                                || notice.eligibility.unusable.is_some()
                                || notice.used_while_other_stage_waits())
                    })
                    .collect();
        }
        for image in &mut contribution.images {
            let target = looklab_schema::ImageRef::new(image.id.as_str())
                .map_err(|_| sqlx::Error::Protocol("image id is invalid".to_owned()))?;
            image.uses = scoped_uses(db, ScopedTarget::Image(&target)).await?;
        }
    }

    let mut groups: HashMap<ActivityKey, ActivityFeed> = HashMap::new();
    for contribution in contributions {
        let key = match contribution.send_nonce {
            Some(nonce) => ActivityKey::Send(nonce),
            None => ActivityKey::Activity {
                day: contribution.created_at.div_euclid(86_400),
                body: contribution.body_id.clone(),
            },
        };
        let source = match &key {
            ActivityKey::Send(_) => ActivitySource::Send,
            ActivityKey::Activity { .. } => ActivitySource::Activity,
        };
        let created_at = contribution.created_at;
        let activity = groups.entry(key).or_insert(ActivityFeed {
            source,
            created_at,
            contributions: Vec::new(),
        });
        activity.created_at = activity.created_at.min(created_at);
        activity.contributions.push(contribution);
    }
    let mut activities: Vec<(ActivityKey, ActivityFeed)> = groups.into_iter().collect();
    activities.sort_by(|(left_key, left), (right_key, right)| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left_key.cmp(right_key))
    });
    Ok(activities
        .into_iter()
        .map(|(_, activity)| activity)
        .collect())
}

#[derive(Clone, Copy)]
enum ScopedTarget<'a> {
    Image(&'a looklab_schema::ImageRef),
    Contribution(&'a looklab_schema::ContributionRef),
}

impl ScopedTarget<'_> {
    fn kind(self) -> looklab_schema::DependencyKind {
        match self {
            Self::Image(_) => looklab_schema::DependencyKind::Image,
            Self::Contribution(_) => looklab_schema::DependencyKind::Contribution,
        }
    }

    fn target(&self) -> &str {
        match self {
            Self::Image(image) => image.as_str(),
            Self::Contribution(contribution) => contribution.as_str(),
        }
    }

    fn evaluated(self, evidence: &crate::model_store::EvidenceMembership) -> bool {
        match self {
            Self::Image(image) => evidence
                .evaluated_images
                .iter()
                .any(|evaluated| evaluated == image),
            Self::Contribution(contribution) => evidence
                .evaluated_contributions
                .iter()
                .any(|evaluated| evaluated == contribution),
        }
    }
}

async fn scoped_uses(
    db: &SqlitePool,
    target: ScopedTarget<'_>,
) -> Result<Vec<ScopedUse>, sqlx::Error> {
    let mut conn = db.acquire().await?;
    let rows = sqlx::query(
        "SELECT r.id, r.candidate_target, r.capability, r.outcome,
                MAX(CASE
                    WHEN r.outcome = 'pass' AND (
                       (p.\"use\" = 'qualified_match' AND p.selected_report_id = r.id)
                       OR EXISTS (SELECT 1 FROM model_effective_bundle_sims b WHERE b.report_id = r.id)
                    ) THEN 2
                    WHEN p.\"use\" = 'experimental_match'
                         AND p.selected_candidate_kind = r.candidate_kind
                         AND p.selected_candidate_id = r.candidate_id
                         AND p.selected_candidate_target = r.candidate_target
                         AND p.selected_candidate_version = r.candidate_version
                         AND r.outcome = 'pass'
                         AND (
                           (p.selected_candidate_kind = 'body_realization'
                            AND EXISTS (
                              SELECT 1 FROM model_realization_revisions rr
                              WHERE rr.id = p.selected_candidate_id
                                AND rr.numerical = 'passed'
                                AND rr.release_gates = 'passed'
                                AND rr.estimator <> 'diagnostic'
                                AND rr.status = 'candidate'))
                           OR
                           (p.selected_candidate_kind = 'shared_family'
                            AND EXISTS (
                              SELECT 1 FROM model_family_heads fh
                              WHERE fh.family || '@' || fh.head_version = p.selected_candidate_id
                                AND fh.head_version = p.selected_candidate_version
                                AND fh.numerical = 'passed'
                                AND fh.release_gates = 'passed'
                                AND fh.applicability = 'current'))
                         ) THEN 1
                    ELSE 0 END) AS selection
         FROM model_dependencies d
         JOIN model_reports r ON r.id = d.owner_id
         LEFT JOIN model_effective_projections p
                ON p.subject_key = r.subject_key
               AND p.capability = r.capability
               AND p.applicability = 'current'
         WHERE d.owner_kind = 'report' AND d.kind = ? AND d.target = ?
         GROUP BY r.id, r.capability, r.outcome
         ORDER BY r.id",
    )
    .bind(target.kind().as_str())
    .bind(target.target())
    .fetch_all(&mut *conn)
    .await?;
    let mut uses = Vec::with_capacity(rows.len());
    for row in rows {
        let report_text = row.try_get::<String, _>("id")?;
        let report = looklab_schema::ModelReportId::parse(&report_text)
            .map_err(|_| sqlx::Error::Protocol("stored report id is invalid".to_owned()))?;
        let evidence = crate::model_store::report_evidence(&mut conn, &report)
            .await
            .map_err(|_| sqlx::Error::Protocol("stored report evidence is invalid".to_owned()))?;
        let evaluated = evidence.is_some_and(|evidence| target.evaluated(&evidence));
        if !evaluated {
            continue;
        }
        let capability = looklab_schema::QualificationCapability::parse(
            row.try_get::<String, _>("capability")?.as_str(),
        )
        .map_err(|_| sqlx::Error::Protocol("stored capability is invalid".to_owned()))?;
        let outcome =
            looklab_schema::AssessmentOutcome::parse(row.try_get::<String, _>("outcome")?.as_str())
                .map_err(|_| {
                    sqlx::Error::Protocol("stored report outcome is invalid".to_owned())
                })?;
        let selection = match row.try_get::<i64, _>("selection")? {
            2 => Some(looklab_schema::SelectionScope::Qualified),
            1 => Some(looklab_schema::SelectionScope::Experimental),
            _ => None,
        };
        let selection = match selection {
            Some(_)
                if !crate::model_store::report_applicable(&mut conn, &report)
                    .await
                    .map_err(|_| {
                        sqlx::Error::Protocol("stored report applicability is invalid".to_owned())
                    })? =>
            {
                None
            }
            selection => selection,
        };
        uses.push(ScopedUse {
            report,
            fit: looklab_schema::FamilyTargetId::parse(row.try_get::<&str, _>("candidate_target")?)
                .map_err(|_| {
                    sqlx::Error::Protocol("stored candidate target is invalid".to_owned())
                })?,
            capability,
            outcome,
            selection,
            applicability: if selection.is_some() {
                looklab_schema::Applicability::Current
            } else {
                looklab_schema::Applicability::Unassessed
            },
        });
    }
    Ok(uses)
}

pub(crate) async fn discard_unmapped_tags(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM unmapped_contributions WHERE contribution_id = ?")
        .bind(contribution.as_str())
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) const DEFERRED_RETENTION_SECONDS: i64 = 180 * 86_400;

pub(crate) async fn renew_settings_retention(
    db: &SqlitePool,
    contributions: &[ContributionId],
    credential: &CredentialId,
) -> Result<Option<i64>, sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_unix();
    let until = now + DEFERRED_RETENTION_SECONDS;
    for id in contributions {
        let eligible = sqlx::query(
            "UPDATE contributions SET deferred_until = ?
             WHERE id = ? AND credential_id = ? AND deferred_until > ? AND status != 'withdrawn'
               AND EXISTS (SELECT 1 FROM unmapped_contributions WHERE contribution_id = ? AND waiting = 1)
               AND NOT EXISTS (SELECT 1 FROM contribution_rejections WHERE contribution_id = ?)",
        )
        .bind(until)
        .bind(id.as_str())
        .bind(credential.as_str())
        .bind(now)
        .bind(id.as_str())
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        if eligible.rows_affected() == 0 {
            return Ok(None);
        }
        sqlx::query("UPDATE deferred_expiries SET due_at = ? WHERE contribution_id = ?")
            .bind(until)
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        let payload = serde_json::to_string(&BlobDeletionPayload {
            contribution_id: id,
        })
        .map_err(|_| sqlx::Error::Protocol("job payload does not serialize".to_owned()))?;
        enqueue_job(&mut tx, JobKind::HardDeleteBlobs, &payload, until).await?;
    }
    tx.commit().await?;
    Ok(Some(until))
}

pub async fn withdraw(
    db: &SqlitePool,
    contribution_ids: &[ContributionId],
    credential_id: &CredentialId,
    delete_after: i64,
    manuals: &Manuals,
) -> Result<Option<i64>, sqlx::Error> {
    let mut tx = db.begin().await?;
    let mut delete_afters = Vec::with_capacity(contribution_ids.len());
    let mut send_nonces = BTreeSet::new();
    let mut camera_ids = BTreeSet::new();
    for contribution_id in contribution_ids {
        let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
            "SELECT credential_id, status, send_nonce, body_id
                 FROM contributions WHERE id = ?",
        )
        .bind(contribution_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((owner, status, send_nonce, body_id)) = row else {
            return Ok(None);
        };
        camera_ids.insert(body_id);
        if owner != credential_id.as_str() {
            return Ok(None);
        }
        if let Some(nonce) = send_nonce {
            send_nonces.insert(nonce);
        }
        let status = ContributionStatus::from_db(&status)
            .ok_or_else(|| sqlx::Error::Protocol("unknown contribution status".to_owned()))?;
        if status == ContributionStatus::Withdrawn {
            let existing: Option<(i64,)> =
                sqlx::query_as("SELECT delete_after FROM withdrawals WHERE contribution_id = ?")
                    .bind(contribution_id.as_str())
                    .fetch_optional(&mut *tx)
                    .await?;
            match existing {
                Some((existing,)) => delete_afters.push(existing),
                None => delete_afters.push(now_unix()),
            }
            continue;
        }

        sqlx::query(
            "UPDATE contributions SET status = 'withdrawn' WHERE id = ? AND status != 'withdrawn'",
        )
        .bind(contribution_id.as_str())
        .execute(&mut *tx)
        .await?;
        discard_unmapped_tags(&mut tx, contribution_id).await?;
        crate::model_events::contribution_withdrawn(&mut tx, contribution_id, now_unix()).await?;
        sqlx::query(
            "UPDATE contribution_images SET meta = json_remove(meta, '$.dynamic_range_priority')
             WHERE contribution_id = ? AND json_type(meta, '$.dynamic_range_priority') IS NOT NULL",
        )
        .bind(contribution_id.as_str())
        .execute(&mut *tx)
        .await?;
        let withdrawal_id = WithdrawalId::new();
        sqlx::query(
            "INSERT INTO withdrawals (id, contribution_id, credential_id, requested_at, delete_after, status)
             VALUES (?, ?, ?, ?, ?, 'pending')",
        )
        .bind(withdrawal_id.as_str())
        .bind(contribution_id.as_str())
        .bind(credential_id.as_str())
        .bind(now_unix())
        .bind(delete_after)
        .execute(&mut *tx)
        .await?;
        let payload = serde_json::to_string(&BlobDeletionPayload { contribution_id })
            .map_err(|_| sqlx::Error::Protocol("job payload does not serialize".to_owned()))?;
        enqueue_job(&mut tx, JobKind::HardDeleteBlobs, &payload, delete_after).await?;
        delete_afters.push(delete_after);
    }
    for nonce in send_nonces {
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM contributions WHERE send_nonce = ? AND status != 'withdrawn'",
        )
        .bind(&nonce)
        .fetch_one(&mut *tx)
        .await?;
        if remaining == 0 {
            let now = now_unix();
            sqlx::query(
                "UPDATE send_manifests SET withdrawn_at = ?
                 WHERE nonce = ? AND withdrawn_at IS NULL",
            )
            .bind(now)
            .bind(&nonce)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE manual_confirmation_occurrences SET withdrawn_at = ?
                 WHERE send_nonce = ? AND withdrawn_at IS NULL",
            )
            .bind(now)
            .bind(&nonce)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE manual_confirmations SET withdrawn_at = ?
                 WHERE id IN (SELECT confirmation_id FROM manual_confirmation_occurrences
                              WHERE send_nonce = ?)
                   AND withdrawn_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM manual_confirmation_occurrences
                                   WHERE confirmation_id = manual_confirmations.id
                                     AND withdrawn_at IS NULL)",
            )
            .bind(now)
            .bind(&nonce)
            .execute(&mut *tx)
            .await?;
        }
    }
    for camera_id in camera_ids {
        let Ok(camera_id) = BodyId::new(&camera_id) else {
            continue;
        };
        let Some(camera) = manuals.camera(&camera_id) else {
            continue;
        };
        let summary = crate::manual_confirm::summary_with(&mut tx, camera).await?;
        crate::manual_confirm::promotion_audit_with(&mut tx, camera, &summary).await?;
    }
    request_publication(&mut tx).await?;
    tx.commit().await?;
    Ok(delete_afters.into_iter().max())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use webauthn_rs_core::proto::{
        AttestationFormat, COSEAlgorithm, COSEEC2Key, COSEKey, COSEKeyType, Credential, ECDSACurve,
        ParsedAttestation, RegisteredExtensions, UserVerificationPolicy,
    };

    fn passkey(counter: u32, backup_state: bool) -> Passkey {
        Credential {
            cred_id: vec![1, 2, 3, 4],
            cred: COSEKey {
                type_: COSEAlgorithm::ES256,
                key: COSEKeyType::EC_EC2(COSEEC2Key {
                    curve: ECDSACurve::SECP256R1,
                    x: vec![0; 32],
                    y: vec![0; 32],
                }),
            },
            counter,
            transports: None,
            user_verified: true,
            backup_eligible: false,
            backup_state,
            registration_policy: UserVerificationPolicy::Required,
            extensions: RegisteredExtensions::none(),
            attestation: ParsedAttestation::default(),
            attestation_format: AttestationFormat::None,
        }
        .into()
    }

    const RAW_ID: [u8; 4] = [1, 2, 3, 4];

    async fn database() -> (tempfile::TempDir, SqlitePool, CredentialId) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = crate::db::open(&dir.path().join("looklab.sqlite3"))
            .await
            .expect("database");
        let credential_id = CredentialId::new();
        let mut tx = db.begin().await.expect("transaction");
        insert_credential(&mut tx, &credential_id, &RAW_ID, &passkey(0, false), None)
            .await
            .expect("credential");
        tx.commit().await.expect("commit");
        (dir, db, credential_id)
    }

    async fn revision(db: &SqlitePool) -> CredentialRevision {
        find_credential(db, &RAW_ID)
            .await
            .expect("credential")
            .expect("credential")
            .revision
    }

    async fn stored_state(db: &SqlitePool) -> (u32, bool) {
        let stored = find_credential(db, &RAW_ID)
            .await
            .expect("credential")
            .expect("credential");
        let credential = Credential::from(stored.passkey);
        (credential.counter, credential.backup_state)
    }

    #[tokio::test]
    async fn a_stale_credential_update_is_rejected() {
        let (_dir, db, credential_id) = database().await;
        let original = revision(&db).await;
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(7, false), &original)
                .await
                .expect("newer update"),
            CredentialUpdate::Applied
        );
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(5, true), &original)
                .await
                .expect("stale update"),
            CredentialUpdate::Stale
        );
        assert_eq!(stored_state(&db).await, (7, false));
    }

    #[tokio::test]
    async fn a_duplicate_credential_update_is_rejected() {
        let (_dir, db, credential_id) = database().await;
        let original = revision(&db).await;
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(1, false), &original)
                .await
                .expect("first update"),
            CredentialUpdate::Applied
        );
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(1, true), &original)
                .await
                .expect("duplicate update"),
            CredentialUpdate::Stale
        );
        assert_eq!(stored_state(&db).await, (1, false));
    }

    #[tokio::test]
    async fn a_zero_counter_credential_update_is_persisted() {
        let (_dir, db, credential_id) = database().await;
        let original = revision(&db).await;
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(0, true), &original)
                .await
                .expect("zero counter update"),
            CredentialUpdate::Applied
        );
        assert_eq!(stored_state(&db).await, (0, true));
    }

    fn feed_report(
        image: &looklab_schema::ImageRef,
        contribution: &looklab_schema::ContributionRef,
    ) -> (
        looklab_schema::ModelReport,
        Vec<looklab_schema::DependencyRef>,
    ) {
        use looklab_schema::{
            AssessmentOutcome, CellId, CombinationBasis, DependencyKind, DependencyRef,
            DependencyTarget, DomainId, FamilyTargetId, LookId, MetricKey, ModelReport,
            ModelSubject, ModelVersionId, OutputEncoding, ProbeSetId, QualificationCapability,
            ReportMetrics, ReportProvenance, ReportScope, RuleRevision, SettingCombination,
            Sha256Hex, SourceRef, SupportedMask, TargetVersion,
        };
        let family = LookId::new("classic-chrome").expect("look");
        let target = FamilyTargetId {
            family: family.clone(),
            version: TargetVersion::new(1).expect("version"),
        };
        let scope = ReportScope {
            points: vec![looklab_schema::AssessedPoint {
                settings: SettingCombination::new(),
                firmware: None,
                wb_mode: None,
            }],
            combination_basis: CombinationBasis::Enumerated,
            defaults_assessed: true,
            output_encoding: OutputEncoding::Srgb,
            colour_cells: vec![CellId::new("cell-0").expect("cell")],
            exposure_cells: Vec::new(),
            assessed_bodies: vec![looklab_schema::BodyId::new("fujifilm/x-t5").expect("body")],
            assessed_domain: DomainId::new("test").expect("domain"),
        };
        let mut metrics = ReportMetrics::new();
        metrics.insert(MetricKey::MedianDe, 1.0);
        metrics.insert(MetricKey::Coverage, 1.0);
        metrics.insert(MetricKey::AssessedCells, 1.0);
        metrics.insert(MetricKey::SupportedCells, 1.0);
        let mut mask = SupportedMask::new();
        mask.insert(CellId::new("cell-0").expect("cell"));
        let report = ModelReport {
            subject: ModelSubject::SharedFamily {
                family: family.clone(),
            },
            candidate: ModelVersionId::SharedFamily { target },
            capability: QualificationCapability::NativePrediction,
            scope,
            provenance: ReportProvenance {
                rule_revision: RuleRevision::new("test/1").expect("rule"),
                fitter: SourceRef::new("fit@1").expect("fitter"),
                evaluator: SourceRef::new("eval@1").expect("evaluator"),
                model: SourceRef::new("model@1").expect("model"),
                probe_set: ProbeSetId::new("v1").expect("probes"),
                effective_options: Sha256Hex::from_bytes([0; 32]),
                partition_policy: Sha256Hex::from_bytes([1; 32]),
                assessment_seeds: vec![1],
            },
            outcome: AssessmentOutcome::Pass,
            metrics,
            native_discrepancy: Default::default(),
            supported_mask: mask,
            limitations: Vec::new(),
            evidence_requests: Vec::new(),
        };
        let dependencies = vec![
            DependencyRef::required(DependencyKind::Image, DependencyTarget::image(image)),
            DependencyRef::required(
                DependencyKind::Contribution,
                DependencyTarget::contribution(contribution),
            ),
        ];
        (report, dependencies)
    }

    #[tokio::test]
    async fn numerical_progress_status_does_not_reveal_moderator_details() {
        use looklab_schema::{BodyRealizationId, ControlEpochId, ModelSubject, SimKey};
        let (_dir, db, credential_id) = database().await;
        let contribution_id = ContributionId::new();
        let other_upload = ContributionId::new();
        let mut conn = db.acquire().await.unwrap();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
              body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', 'fujifilm/x-t5',
                     '1.0', 'classic_chrome', '[]', 'accepted', 0)",
        )
        .bind(contribution_id.as_str())
        .bind(credential_id.as_str())
        .execute(&mut *conn)
        .await
        .unwrap();
        let subject = ModelSubject::BodyRealization {
            realization: BodyRealizationId {
                body: BodyId::new("fujifilm/x-t5").unwrap(),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new("classic_chrome").unwrap(),
            },
        };
        crate::model_store::register_subject(&mut conn, &subject, 0)
            .await
            .unwrap();
        let digest = "42".repeat(32);
        let failure = serde_json::json!({
            "block": "joint",
            "report": {
                "origin": "FinalStage",
                "certificate": {"Unresolved": {"termination": "BoundNotDecisive"}},
                "bounds": {"lower": 0.0005, "upper": 0.002},
                "work": null
            }
        });
        let added = serde_json::json!([
            {"id": other_upload.as_str(), "body": "fujifilm/x-t5", "uploaded_at": 123}
        ]);
        sqlx::query(
            "INSERT INTO model_numerical_blockers
             (kind, scope, subject_key, input_digest, blocked_at, failure, added_evidence)
             VALUES ('family', 'classic-chrome', ?, ?, 10, ?, ?)",
        )
        .bind(subject.key().as_str())
        .bind(&digest)
        .bind(failure.to_string())
        .bind(added.to_string())
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);
        let feed = status_feed(&db, &credential_id).await.unwrap();
        let contribution = feed
            .iter()
            .flat_map(|entry| &entry.contributions)
            .find(|entry| entry.id == contribution_id)
            .unwrap();
        let Some(ContributionWait::NumericalProgress { message }) = &contribution.waiting else {
            panic!("expected numerical progress status");
        };
        assert!(message.contains("accepted and stored"));
        assert!(message.contains("moderator"));
        assert!(message.contains("not an error on your side"));
        let serialized = serde_json::to_string(&feed).unwrap();
        for private in [
            digest.as_str(),
            other_upload.as_str(),
            "input_digest",
            "added_evidence",
            "BoundNotDecisive",
            "0.0005",
            "0.002",
        ] {
            assert!(
                !serialized.contains(private),
                "contributor feed exposed {private}"
            );
        }
    }

    #[tokio::test]
    async fn scoped_uses_requires_evaluated_provenance_and_applicability() {
        let (_dir, db, credential_id) = database().await;
        let contribution_id = ContributionId::new();
        let image_id = ContributionImageId::new();
        let mut conn = db.acquire().await.expect("connection");
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
              body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, ?, ?, 'pow', 'library', 'native', 'fujifilm/x-t5',
                     '1.0', 'classic_chrome', '[]', 'pending', 0)",
        )
        .bind(contribution_id.as_str())
        .bind(credential_id.as_str())
        .bind([0u8; 32].as_slice())
        .bind([0u8; 1].as_slice())
        .execute(&mut *conn)
        .await
        .expect("contribution");
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, status)
             VALUES (?, ?, ?, 1, '{}', 'pending')",
        )
        .bind(image_id.as_str())
        .bind(contribution_id.as_str())
        .bind([1u8; 32].as_slice())
        .execute(&mut *conn)
        .await
        .expect("image");
        let image = looklab_schema::ImageRef::new(image_id.as_str()).expect("image ref");
        let contribution = looklab_schema::ContributionRef::new(contribution_id.as_str())
            .expect("contribution ref");
        let (report, dependencies) = feed_report(&image, &contribution);
        let empty = crate::model_store::EvidenceMembership {
            evaluated_images: Vec::new(),
            ..Default::default()
        };
        let empty_report =
            crate::model_store::insert_report(&mut conn, &report, &dependencies, &[], &empty, 0)
                .await
                .expect("empty report");
        let evaluated = crate::model_store::EvidenceMembership {
            evaluated_images: vec![image.clone()],
            evaluated_contributions: vec![contribution.clone()],
            ..Default::default()
        };
        let evaluated_report = crate::model_store::insert_report(
            &mut conn,
            &report,
            &dependencies,
            &[],
            &evaluated,
            0,
        )
        .await
        .expect("evaluated report");
        sqlx::query(
            "INSERT INTO look_versions (id, look, version, status, created_at)
             VALUES ('classic-chrome-1', 'classic-chrome', 1, 'published', 0)",
        )
        .execute(&mut *conn)
        .await
        .expect("look version");
        sqlx::query(
            "INSERT INTO model_family_heads
             (family, head_version, source_limited, numerical, release_gates, report_id,
              assessed_generation, applicability, invalidated_reason, updated_at)
             VALUES ('classic-chrome', 1, 0, 'passed', 'passed', NULL, 0, 'current', NULL, 0)",
        )
        .execute(&mut *conn)
        .await
        .expect("family head");
        sqlx::query(
            "INSERT INTO model_current_projections
             (subject_key, \"use\", capability, scope_key, selected_report_id,
              selected_candidate_kind, selected_candidate_id, selected_candidate_target,
              selected_candidate_version, pending_generation, applicability, updated_at)
             VALUES (?, 'experimental_match', 'native_prediction', ?, NULL, 'shared_family',
                     ?, ?, 1, 0, 'current', 0)",
        )
        .bind(report.subject.key().as_str())
        .bind(report.scope.key().as_str())
        .bind(report.candidate.candidate_id())
        .bind(report.candidate.candidate_id())
        .execute(&mut *conn)
        .await
        .expect("projection");
        drop(conn);
        let feed = status_feed(&db, &credential_id).await.expect("feed");
        let entry = feed
            .iter()
            .flat_map(|activity| &activity.contributions)
            .find(|entry| entry.id == contribution_id)
            .expect("contribution feed");
        assert_eq!(entry.uses.len(), 1);
        assert_eq!(entry.uses[0].report, evaluated_report);
        assert_ne!(entry.uses[0].report, empty_report);
        assert_eq!(
            entry.uses[0].selection,
            Some(looklab_schema::SelectionScope::Experimental)
        );
        let image_entry = entry
            .images
            .iter()
            .find(|entry| entry.id == image_id)
            .expect("image feed");
        assert_eq!(image_entry.uses.len(), 1);
        assert_eq!(
            image_entry.uses[0].selection,
            Some(looklab_schema::SelectionScope::Experimental)
        );
        let mut conn = db.acquire().await.expect("connection");
        crate::model_store::invalidate(
            &mut conn,
            &dependencies[0],
            looklab_schema::InvalidationReason::EvidenceLoss,
            1,
        )
        .await
        .expect("invalidate");
        drop(conn);
        let feed = status_feed(&db, &credential_id).await.expect("feed");
        let entry = feed
            .iter()
            .flat_map(|activity| &activity.contributions)
            .find(|entry| entry.id == contribution_id)
            .expect("contribution feed");
        assert_eq!(entry.uses.len(), 1);
        assert_eq!(entry.uses[0].selection, None);
        assert_eq!(
            entry.uses[0].applicability,
            looklab_schema::Applicability::Unassessed
        );
    }

    #[tokio::test]
    async fn fit_sample_counts_are_visible_to_training_contributors_only() {
        use crate::model_store::{
            self, EvidenceMembership, EvidenceRole, EvidenceRoleAssignment, NewRealizationRevision,
            RealizationEstimator, RealizationStage,
        };
        use looklab_schema::{
            BodyRealizationId, BodyRealizationVersionId, BodyStateVersion, CandidateSafety,
            ContributionRef, ControlEpochId, FamilyTargetId, FitSampleCounts, FitSampleNotice,
            LookId, RealizationRevisionId, RealizationStatus, RealizationVersion, SafetyCheck,
            Sha256Hex, SimKey, TargetVersion,
        };

        let (_dir, db, credential) = database().await;
        let other = CredentialId::new();
        let mut tx = db.begin().await.unwrap();
        insert_credential(&mut tx, &other, &[5, 6, 7, 8], &passkey(0, false), None)
            .await
            .unwrap();
        let training = ContributionId::new();
        let assessment = ContributionId::new();
        for (id, owner) in [(&training, &credential), (&assessment, &other)] {
            sqlx::query(
                "INSERT INTO contributions
                 (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
                  body_id, firmware_version, sim_key, settings, status, created_at)
                 VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', 'fujifilm/x-t5',
                         '1.0', 'classic_chrome', '[]', 'accepted', 0)",
            )
            .bind(id.as_str())
            .bind(owner.as_str())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        let realization = BodyRealizationId {
            body: BodyId::new("fujifilm/x-t5").unwrap(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new("classic_chrome").unwrap(),
        };
        let target = FamilyTargetId {
            family: LookId::new("classic-chrome").unwrap(),
            version: TargetVersion::new(1).unwrap(),
        };
        sqlx::query(
            "INSERT INTO look_versions (id, look, version, status, created_at)
             VALUES ('classic-chrome-1', 'classic-chrome', 1, 'published', 0)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        let hash = Sha256Hex::from_bytes([0; 32]).to_hex();
        sqlx::query(
            "INSERT INTO model_body_states (body, version, stage, input_transform_sha256,
             body_params_sha256, gauge_sha256, created_at)
             VALUES (?, 1, 'native', ?, ?, ?, 0)",
        )
        .bind(realization.body.as_str())
        .bind(&hash)
        .bind(&hash)
        .bind(&hash)
        .execute(&mut *tx)
        .await
        .unwrap();
        let membership = EvidenceMembership {
            roles: vec![
                EvidenceRoleAssignment {
                    contribution: ContributionRef::new(training.as_str()).unwrap(),
                    role: EvidenceRole::Training,
                },
                EvidenceRoleAssignment {
                    contribution: ContributionRef::new(assessment.as_str()).unwrap(),
                    role: EvidenceRole::Assessment,
                },
            ],
            ..Default::default()
        };
        let mut notices = Vec::new();
        for (ordinal, counts) in [
            (1, Some(FitSampleCounts::pinned_look_domain(24, 1))),
            (2, Some(FitSampleCounts::pinned_look_domain(25, 0))),
            (3, None),
        ] {
            let version = RealizationVersion::new(ordinal).unwrap();
            model_store::insert_realization_revision(
                &mut tx,
                &NewRealizationRevision {
                    subject: &realization,
                    version,
                    stage: RealizationStage::Native,
                    estimator: RealizationEstimator::Conditional,
                    target: &target,
                    body_state_version: BodyStateVersion::new(1).unwrap(),
                    input_transform_version: 1,
                    realization_params_version: 1,
                    control_response_version: 1,
                    clip_k: 0.03,
                    fit_sample_counts: counts,
                    status: RealizationStatus::Candidate,
                    status_reason: None,
                    safety: CandidateSafety {
                        numerical: SafetyCheck::Passed,
                        release_gates: SafetyCheck::Passed,
                    },
                    artifacts: &[],
                    dependencies: &[],
                },
                0,
            )
            .await
            .unwrap();
            let fit = BodyRealizationVersionId {
                realization: realization.clone(),
                version,
                target: target.clone(),
            };
            let id = RealizationRevisionId::for_version(&fit);
            model_store::record_realization_fit_contributions(
                &mut tx,
                &id,
                RealizationStage::Native,
                &membership,
            )
            .await
            .unwrap();
            assert_eq!(
                model_store::realization_revision(&mut tx, &id)
                    .await
                    .unwrap()
                    .unwrap()
                    .fit_sample_counts,
                counts,
            );
            if let Some(counts) = counts.filter(|counts| counts.excluded.samples > 0) {
                notices.push(FitSampleNotice { fit, counts });
            }
        }
        tx.commit().await.unwrap();
        let feed = status_feed(&db, &credential).await.unwrap();
        let contribution = &feed[0].contributions[0];
        assert_eq!(contribution.status, ContributionStatus::Accepted);
        assert_eq!(contribution.fit_sample_notices, notices);
        let other_feed = status_feed(&db, &other).await.unwrap();
        assert!(other_feed[0].contributions[0].fit_sample_notices.is_empty());
        assert_eq!(
            model_store::realization_fit_notices(&db, None)
                .await
                .unwrap(),
            notices
        );
    }

    #[tokio::test]
    async fn pinned_fit_waiting_outcomes_retain_uploads_without_revisions() {
        use looklab_schema::{
            BodyRealizationId, CaptureEligibility, CaptureUnusableReason, ControlEpochId,
            FamilyTargetId, ImageRef, LookId, NotFittedReason, PinnedFitScope, SampleExclusion,
            SampleExclusionReason, Sha256Hex, StartingNuisances, TargetVersion,
        };
        let (_dir, db, credential) = database().await;
        let contribution = ContributionId::new();
        let image = ContributionImageId::new();
        let realization = BodyRealizationId {
            body: BodyId::new("fujifilm/x-t5").unwrap(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new("classic_chrome").unwrap(),
        };
        let target = FamilyTargetId {
            family: LookId::new("classic-chrome").unwrap(),
            version: TargetVersion::new(1).unwrap(),
        };
        let mut tx = db.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
              body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', 'fujifilm/x-t5',
                     '1.0', 'classic_chrome', '[]', 'accepted', 0)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, status)
             VALUES (?, ?, ?, 5, '{}', 'accepted')",
        )
        .bind(image.as_str())
        .bind(contribution.as_str())
        .bind([1u8; 32].as_slice())
        .execute(&mut *tx)
        .await
        .unwrap();
        let reason = NotFittedReason::NoUsableCapture;
        let eligibility = CaptureEligibility {
            image: 0,
            offered: 5,
            used: 0,
            excluded: SampleExclusion {
                reason: SampleExclusionReason::PinnedLookDomain,
                samples: 3,
            },
            unusable: Some(CaptureUnusableReason::StartingStateOutsidePinnedLookDomain),
            starting_nuisances: StartingNuisances {
                exposure: 0.5,
                wb_log_r: 0.0,
                wb_log_b: -0.5,
            },
        };
        let digest = Sha256Hex::from_bytes([42; 32]);
        for scope in [
            PinnedFitScope::Realization,
            PinnedFitScope::Recipe,
            PinnedFitScope::ExperimentalCalibration,
        ] {
            crate::model_store::record_pinned_fit_outcome(
                &mut tx,
                crate::model_store::PinnedFitOutcome {
                    subject: &realization,
                    target: &target,
                    scope,
                    fit_digest: digest,
                    waiting: Some(reason),
                    completed: true,
                    created_at: 1,
                },
                [(ImageRef::new(image.as_str()).unwrap(), &eligibility)],
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        let feed = status_feed(&db, &credential).await.unwrap();
        let item = &feed[0].contributions[0];
        assert_eq!(item.status, ContributionStatus::Accepted);
        assert_eq!(item.images[0].status, ImageStatus::Accepted);
        assert_eq!(item.pinned_capture_notices.len(), 3);
        assert!(
            item.pinned_capture_notices
                .iter()
                .all(|notice| notice.waiting == Some(reason)
                    && notice.eligibility == eligibility
                    && notice.fit_digest == digest)
        );
        let queue = crate::admin::mod_queue(
            &db,
            Tier::Seeder,
            &looklab_schema::ManualCatalog {
                catalog_version: looklab_schema::MANUAL_CATALOG_VERSION,
                cameras: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(queue.pinned_capture_notices, item.pinned_capture_notices);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM model_realization_revisions")
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        let zero = CaptureEligibility {
            offered: 0,
            used: 0,
            excluded: SampleExclusion {
                samples: 0,
                ..eligibility.excluded
            },
            unusable: None,
            ..eligibility
        };
        let mut tx = db.begin().await.unwrap();
        crate::model_store::record_pinned_fit_outcome(
            &mut tx,
            crate::model_store::PinnedFitOutcome {
                subject: &realization,
                target: &target,
                scope: PinnedFitScope::Realization,
                fit_digest: Sha256Hex::from_bytes([43; 32]),
                waiting: None,
                completed: false,
                created_at: 2,
            },
            [(ImageRef::new(image.as_str()).unwrap(), &zero)],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let notices = crate::model_store::pinned_capture_notices(&db, None)
            .await
            .unwrap();
        assert_eq!(
            notices
                .iter()
                .find(|notice| notice.scope == PinnedFitScope::Realization)
                .unwrap()
                .eligibility,
            zero
        );
        assert_eq!(
            status_feed(&db, &credential).await.unwrap()[0].contributions[0]
                .pinned_capture_notices
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_zero_counter_assertion_keeps_the_stored_counter() {
        let (_dir, db, credential_id) = database().await;
        let original = revision(&db).await;
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(7, false), &original)
                .await
                .expect("counted update"),
            CredentialUpdate::Applied
        );
        let current = revision(&db).await;
        assert_eq!(
            update_credential_passkey(&db, &credential_id, &passkey(7, true), &current)
                .await
                .expect("zero counter update"),
            CredentialUpdate::Applied
        );
        assert_eq!(stored_state(&db).await, (7, true));
    }
}
