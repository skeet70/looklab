// SPDX-License-Identifier: AGPL-3.0-or-later
//! Proposals, evidence, discussion and community data snapshots ([docs/08 §4 §6]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use looklab_publish::{RoundTripReport, reference_round_trip};
use looklab_schema::{
    Evidence, FIXTURE_MANIFEST, FixtureDonation, FixtureFileName, LabeledTag, LookId, LutBase,
    LutEncoding, LutFile, LutLookProposal, Placement, ProposalImportState, ProposalKind,
    ProposalStatus, ProposalSummary, ProposalView, SNAPSHOT_MANIFEST, Sha256Hex, SnapshotManifest,
    ValidatedPayload, apply_sim_mapping, body_export_path, content_hash, encode_proposal,
    fixture_manifest_toml, interface_export_path, mapping_status_supported, schema_export_path,
    validate_confirmation, validate_proposal,
};
use looklab_trust::Actor;
use looklab_upload::CommunitySnapshotVersion;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, MutexGuard};

use crate::admin::{self, AdminError, ModDecision};
use crate::blob::{BlobHash, BlobStore};
use crate::body_schema::{Bodies, BodiesError};
use crate::db::now_unix;
use crate::ids::{BlobAttemptId, ContributionId, CredentialId, ProposalId, ProposalMessageId};
use crate::state::AppState;

const MAX_MESSAGE_CHARS: usize = 2000;
const SNAPSHOT_MANIFEST_MAX_BYTES: u64 = 4096;
const MAX_EXPORT_NAME_BYTES: usize = 200;
const ROUND_TRIP_TIMEOUT: Duration = Duration::from_secs(20);

static SNAPSHOT_LOCK: Mutex<()> = Mutex::const_new(());

#[derive(Debug, thiserror::Error)]
pub enum ProposalError {
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("moderation: {0}")]
    Admin(#[from] AdminError),
    #[error("the credential is blocked from new contributions")]
    Blocked,
    #[error("the payload is invalid: {0}")]
    InvalidPayload(String),
    #[error("the fixture consent is invalid: {0}")]
    InvalidFixture(String),
    #[error("the proposal is unknown")]
    UnknownProposal,
    #[error("the proposal is closed")]
    Closed,
    #[error("the interface profile cannot be baked: {0}")]
    RoundTrip(String),
    #[error("the round-trip simulation timed out")]
    RoundTripTimeout,
    #[error("snapshot: {0}")]
    Snapshot(String),
    #[error("snapshot storage: {0}")]
    Storage(String),
    #[error("the stored record is not readable")]
    Corrupt,
}

#[derive(Debug, Clone)]
pub struct Submission {
    pub kind: ProposalKind,
    pub payload: String,
    pub fixtures: Vec<FixtureDonation>,
    pub lut: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Submitted {
    pub view: ProposalView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round_trip: Option<RoundTripReport>,
}

/// # Errors
/// A profile the exporter cannot bake, or an invalid schema document.
pub fn round_trip_report(payload: &str) -> Result<RoundTripReport, ProposalError> {
    let ValidatedPayload::InterfaceProfile(profile) =
        validate_proposal(ProposalKind::InterfaceProfile, payload)
            .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?
    else {
        return Err(ProposalError::InvalidPayload(
            "not an interface profile".to_owned(),
        ));
    };
    reference_round_trip(&profile).map_err(|error| ProposalError::RoundTrip(error.to_string()))
}

fn join_errors(errors: &[looklab_schema::ValidationError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

async fn verify_fixture_upload(
    state: &AppState,
    credential: &CredentialId,
    donation: &FixtureDonation,
) -> Result<(), ProposalError> {
    let Some(source) = &donation.source else {
        return Ok(());
    };
    if source != &looklab_schema::fixture_source(donation.sha256) {
        return Err(ProposalError::InvalidFixture(
            "the source does not name this file's digest".to_owned(),
        ));
    }
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT file, size FROM fixture_uploads WHERE sha256 = ? AND credential_id = ?",
    )
    .bind(donation.sha256.as_bytes().as_slice())
    .bind(credential.as_str())
    .fetch_optional(&state.db)
    .await?;
    let Some((file, size)) = row else {
        return Err(ProposalError::InvalidFixture(
            "the fixture was not uploaded by this credential".to_owned(),
        ));
    };
    if file != donation.file || u64::try_from(size).ok() != Some(donation.size) {
        return Err(ProposalError::InvalidFixture(
            "the uploaded fixture does not match the donation".to_owned(),
        ));
    }
    let present = state
        .blobs
        .get(BlobHash::from_bytes(*donation.sha256.as_bytes()))
        .map_err(|_| {
            ProposalError::InvalidFixture("the uploaded fixture is unreadable".to_owned())
        })?
        .is_some_and(|bytes| bytes.len() as u64 == donation.size);
    if !present {
        return Err(ProposalError::InvalidFixture(
            "the uploaded fixture is missing or the wrong size".to_owned(),
        ));
    }
    Ok(())
}

fn verify_lut_bytes(file: &LutFile, bytes: &[u8]) -> Result<(), ProposalError> {
    if bytes.len() as u64 != file.size {
        return Err(ProposalError::InvalidFixture(
            "the uploaded LUT does not match the proposal's size".to_owned(),
        ));
    }
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    if digest != *file.sha256.as_bytes() {
        return Err(ProposalError::InvalidFixture(
            "the uploaded LUT does not match the proposal's digest".to_owned(),
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ProposalError::InvalidFixture("the LUT is not text".to_owned()))?;
    let cube = looklab_export::read_cube(text)
        .map_err(|error| ProposalError::InvalidFixture(error.to_string()))?;
    looklab_export::lut_data_from_cube(&cube)
        .map_err(|error| ProposalError::InvalidFixture(error.to_string()))?;
    Ok(())
}

/// Rejects a Look base that is not released.
async fn lut_base_admissible(
    db: &SqlitePool,
    blobs: &dyn crate::blob::BlobStore,
    encoding: &LutEncoding,
) -> Result<(), ProposalError> {
    let LutEncoding::Display { base } = encoding else {
        return Ok(());
    };
    let LutBase::Look { look, version } = base else {
        looklab_model::file::BaseReference::try_from(base)
            .map_err(|error| ProposalError::InvalidPayload(error.to_string()))?;
        return Ok(());
    };
    if look.as_str() == looklab_model::file::NEUTRAL_BASELINE_SLUG
        && version.as_str() == looklab_model::file::NEUTRAL_BASELINE_VERSION
    {
        return Ok(());
    }
    let major = version
        .as_str()
        .split('.')
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| {
            ProposalError::InvalidPayload("the base Look version is not a release".to_owned())
        })?;
    let released: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM look_versions
         WHERE look = ? AND version = ? AND status IN ('published', 'rooted')",
    )
    .bind(look.as_str())
    .bind(i64::from(major))
    .fetch_one(db)
    .await?;
    if released == 0 {
        return Err(ProposalError::InvalidPayload(
            "the selected base Look version is not published".to_owned(),
        ));
    }
    let artifacts: Option<String> = sqlx::query_scalar(
        "SELECT m.artifacts FROM look_versions v
         JOIN version_manifests m ON m.look_version_id = v.id
         WHERE v.look = ? AND v.version = ? AND v.status IN ('published', 'rooted')
         ORDER BY v.version DESC LIMIT 1",
    )
    .bind(look.as_str())
    .bind(i64::from(major))
    .fetch_optional(db)
    .await?;
    let Some(artifacts) = artifacts else {
        return Err(ProposalError::InvalidPayload(
            "the selected base Look version is not published".to_owned(),
        ));
    };
    let artifacts: Vec<crate::admin::ManifestArtifact> =
        serde_json::from_str(&artifacts).map_err(|_| ProposalError::Corrupt)?;
    let document = artifacts
        .iter()
        .find(|artifact| artifact.name == looklab_publish::DOCUMENT_ARTIFACT);
    let source = artifacts
        .iter()
        .find(|artifact| artifact.name == looklab_publish::SOURCE_LUT_ARTIFACT);
    match (document, source) {
        (Some(document), None) => {
            let hash = BlobHash::from_hex(&document.sha256).ok_or(ProposalError::Corrupt)?;
            let bytes = blobs
                .get(hash)
                .map_err(|_| ProposalError::Corrupt)?
                .ok_or(ProposalError::Corrupt)?;
            if BlobHash::of(&bytes) != hash {
                return Err(ProposalError::Corrupt);
            }
            let document =
                looklab_model::LookDocument::decode(&bytes).map_err(|_| ProposalError::Corrupt)?;
            if document.file.look.slug.as_str() != look.as_str()
                || document.file.look.version.as_str() != version.as_str()
            {
                return Err(ProposalError::InvalidPayload(
                    "the selected base Look version is not published".to_owned(),
                ));
            }
            if document.match_refusal() == Some(looklab_model::file::MatchRefusal::Unsupported) {
                return Err(ProposalError::InvalidPayload(
                    "the selected base Look version is not a usable rendering".to_owned(),
                ));
            }
        }
        (None, Some(source)) => {
            let hash = BlobHash::from_hex(&source.sha256).ok_or(ProposalError::Corrupt)?;
            let bytes = blobs
                .get(hash)
                .map_err(|_| ProposalError::Corrupt)?
                .ok_or(ProposalError::Corrupt)?;
            if BlobHash::of(&bytes) != hash {
                return Err(ProposalError::Corrupt);
            }
            let descriptor = looklab_publish::SourceLutPreview::decode(&bytes)
                .map_err(|_| ProposalError::Corrupt)?;
            if descriptor.look.slug.as_str() != look.as_str()
                || descriptor.look.version.as_str() != version.as_str()
            {
                return Err(ProposalError::InvalidPayload(
                    "the selected base Look version is not published".to_owned(),
                ));
            }
        }
        _ => return Err(ProposalError::Corrupt),
    }
    Ok(())
}

/// True when the link already has a release or an open proposal.
async fn lut_look_conflict(db: &SqlitePool, look: &str) -> Result<bool, ProposalError> {
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ?")
        .bind(look)
        .fetch_one(db)
        .await?;
    if versions > 0 {
        return Ok(true);
    }
    let payloads: Vec<(String,)> = sqlx::query_as(
        "SELECT p.payload FROM proposals p
         WHERE p.type = 'lut_look'
           AND (p.status IN ('pending', 'needs_info')
                OR (p.status = 'approved'
                    AND NOT EXISTS (SELECT 1 FROM lut_imports i WHERE i.proposal_id = p.id)
                    AND NOT EXISTS (SELECT 1 FROM lut_import_failures f WHERE f.proposal_id = p.id)))",
    )
    .fetch_all(db)
    .await?;
    for (payload,) in payloads {
        if let Ok(ValidatedPayload::LutLook(proposal)) =
            validate_proposal(ProposalKind::LutLook, &payload)
            && proposal.look.as_str() == look
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn lut_look_conflict_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    look: &str,
) -> Result<bool, sqlx::Error> {
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ?")
        .bind(look)
        .fetch_one(&mut **tx)
        .await?;
    if versions > 0 {
        return Ok(true);
    }
    let payloads: Vec<(String,)> = sqlx::query_as(
        "SELECT p.payload FROM proposals p
         WHERE p.type = 'lut_look'
           AND (p.status IN ('pending', 'needs_info')
                OR (p.status = 'approved'
                    AND NOT EXISTS (SELECT 1 FROM lut_imports i WHERE i.proposal_id = p.id)
                    AND NOT EXISTS (SELECT 1 FROM lut_import_failures f WHERE f.proposal_id = p.id)))",
    )
    .fetch_all(&mut **tx)
    .await?;
    for (payload,) in payloads {
        if let Ok(ValidatedPayload::LutLook(proposal)) =
            validate_proposal(ProposalKind::LutLook, &payload)
            && proposal.look.as_str() == look
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn round_trip(payload: String) -> Result<RoundTripReport, ProposalError> {
    let task = tokio::task::spawn_blocking(move || round_trip_report(&payload));
    match tokio::time::timeout(ROUND_TRIP_TIMEOUT, task).await {
        Ok(joined) => joined.map_err(|_| ProposalError::Corrupt)?,
        Err(_) => Err(ProposalError::RoundTripTimeout),
    }
}

pub async fn submit(
    state: &AppState,
    credential: &CredentialId,
    submission: Submission,
) -> Result<Submitted, ProposalError> {
    let validated = validate_proposal(submission.kind, &submission.payload)
        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
    for donation in &submission.fixtures {
        donation
            .validate()
            .map_err(|errors| ProposalError::InvalidFixture(join_errors(&errors)))?;
        verify_fixture_upload(state, credential, donation).await?;
    }
    if let ValidatedPayload::Body(body) = &validated
        && !mapping_status_supported(body, &submission.fixtures)
    {
        return Err(ProposalError::InvalidPayload(
            "mapping_status: a fixture-backed body needs a fixture donation for it".to_owned(),
        ));
    }
    let mut lut_row: Option<(String, u64, [u8; 32])> = None;
    let mut lut_look: Option<String> = None;
    if let ValidatedPayload::LutLook(look) = &validated {
        let Some(bytes) = submission.lut.as_deref() else {
            return Err(ProposalError::InvalidPayload(
                "a custom-look proposal needs its LUT file in the same request".to_owned(),
            ));
        };
        verify_lut_bytes(&look.lut, bytes)?;
        if look.look.as_str() == looklab_schema::RESERVED_LUT_LOOK_SLUG {
            return Err(ProposalError::InvalidPayload(
                "the neutral baseline link is reserved; propose a different name".to_owned(),
            ));
        }
        let pending: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size), 0) FROM lut_uploads WHERE credential_id = ?",
        )
        .bind(credential.as_str())
        .fetch_one(&state.db)
        .await?;
        let pending = u64::try_from(pending).map_err(|_| ProposalError::Corrupt)?;
        if pending.saturating_add(look.lut.size) > looklab_schema::MAX_CREDENTIAL_LUT_BYTES {
            return Err(ProposalError::InvalidPayload(
                "the credential's pending LUT storage is full; wait for moderation".to_owned(),
            ));
        }
        lut_base_admissible(&state.db, state.blobs.as_ref(), &look.encoding).await?;
        lut_row = Some((
            look.lut.file.clone(),
            look.lut.size,
            *look.lut.sha256.as_bytes(),
        ));
        lut_look = Some(look.look.as_str().to_owned());
        if lut_look_conflict(&state.db, look.look.as_str()).await? {
            return Err(ProposalError::InvalidPayload(
                "the look link already has published versions or an open proposal; propose a different name"
                    .to_owned(),
            ));
        }
    } else if submission.lut.is_some() {
        return Err(ProposalError::InvalidPayload(
            "a LUT attachment is only valid for a custom-look proposal".to_owned(),
        ));
    }
    let summary = if let ValidatedPayload::SchemaChange(schema) = &validated {
        // Use the active catalogue, never an unexposed pending snapshot, for
        // the immutable submission-time review baseline.
        let bodies = state.bodies.read().await;
        let base = if bodies.get(&schema.body).is_some() {
            let version = bodies.current_version().get();
            if version == 0 {
                baseline_documents(state)?
                    .remove(&schema_export_path(&schema.body))
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(|_| ProposalError::Corrupt)?
            } else {
                let path = state
                    .config
                    .snapshot_dir
                    .join(format!("v{version}"))
                    .join(schema_export_path(&schema.body));
                Some(
                    std::fs::read_to_string(path)
                        .map_err(|error| ProposalError::Snapshot(error.to_string()))?,
                )
            }
        } else {
            None
        };
        looklab_schema::schema_proposal_summary(&validated, base.as_deref(), &submission.payload)
    } else {
        validated.summary()
    };
    let evidence: Vec<Evidence> = submission
        .fixtures
        .iter()
        .map(|donation| Evidence::Fixture {
            donation: donation.clone(),
        })
        .collect();
    let round_trip = match &validated {
        ValidatedPayload::InterfaceProfile(_) => {
            Some(round_trip(submission.payload.clone()).await?)
        }
        _ => None,
    };
    let evidence_json = serde_json::to_string(&evidence).map_err(|_| ProposalError::Corrupt)?;
    let round_trip_json = match &round_trip {
        Some(report) => Some(serde_json::to_string(report).map_err(|_| ProposalError::Corrupt)?),
        None => None,
    };
    let id = ProposalId::new();
    let created_at = now_unix();
    let lut_bytes = submission.lut;
    let attempt = lut_row.as_ref().map(|_| BlobAttemptId::new());
    if let (Some((_, _, sha256)), Some(attempt)) = (&lut_row, &attempt) {
        crate::store::stage_blobs(
            &state.db,
            attempt,
            &[*sha256],
            created_at + crate::store::STAGED_TTL_SECONDS,
        )
        .await?;
    }
    let summary_text = summary.text();
    let pending_proposal = PendingProposal {
        id: &id,
        credential: Some(credential),
        kind: submission.kind,
        payload: submission.payload.as_str(),
        summary: summary_text.as_str(),
        evidence: evidence_json.as_str(),
        created_at,
        round_trip: round_trip_json.as_deref(),
    };
    let result = async {
        let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
        if crate::store::intake_blocked_conn(&mut tx, credential).await? {
            return Err(ProposalError::Blocked);
        }
        if let (Some((file, size, sha256)), Some(attempt), Some(bytes)) =
            (&lut_row, &attempt, &lut_bytes)
        {
            if !crate::store::reservation_live(&mut tx, attempt, 1).await? {
                return Err(ProposalError::Snapshot(
                    "the LUT upload reservation expired".to_owned(),
                ));
            }
            if let Some(look) = &lut_look
                && lut_look_conflict_tx(&mut tx, look).await?
            {
                return Err(ProposalError::InvalidPayload(
                    "the look link already has published versions or an open proposal; propose a different name"
                        .to_owned(),
                ));
            }
            insert_pending(&mut tx, pending_proposal).await?;
            let store = state.blobs.clone();
            let bytes = bytes.clone();
            let hash = BlobHash::from_bytes(*sha256);
            let pending: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(size), 0) FROM lut_uploads WHERE credential_id = ?",
            )
            .bind(credential.as_str())
            .fetch_one(&mut *tx)
            .await?;
            let pending = u64::try_from(pending).map_err(|_| ProposalError::Corrupt)?;
            if pending.saturating_add(*size) > looklab_schema::MAX_CREDENTIAL_LUT_BYTES {
                return Err(ProposalError::InvalidPayload(
                    "the credential's pending LUT storage is full; wait for moderation"
                        .to_owned(),
                ));
            }
            let (mut tx, ()) =
                crate::blob::write_guarded(tx, move || ((), store.put(hash, &bytes)))
                    .await
                    .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
            insert_lut_upload(
                &mut tx,
                &id,
                sha256,
                Some(credential),
                file,
                i64::try_from(*size).map_err(|_| ProposalError::Corrupt)?,
                created_at,
            )
            .await?;
            crate::store::clear_staged(&mut tx, attempt).await?;
            tx.commit().await?;
        } else {
            insert_pending(&mut tx, pending_proposal).await?;
            tx.commit().await?;
        }
        Ok(())
    }
    .await;
    if result.is_err()
        && let Some(attempt) = &attempt
    {
        let _ = crate::store::abandon_staged(&state.db, attempt).await;
    }
    result?;
    let experimental = if validated.has_experimental_labels() {
        apply_experimental(state, credential, &id, &validated, &submission.payload).await?
    } else {
        false
    };
    Ok(Submitted {
        view: ProposalView {
            id: id.as_str().try_into().map_err(|_| ProposalError::Corrupt)?,
            kind: submission.kind,
            summary,
            status: ProposalStatus::Pending,
            experimental,
            evidence,
            created_at,
            import: None,
        },
        round_trip,
    })
}

#[derive(Clone, Copy)]
struct SettingsScope<'a> {
    body: &'a looklab_schema::BodyId,
    mapping: Option<&'a looklab_schema::MappingProposal>,
}

impl<'a> SettingsScope<'a> {
    fn of(payload: &'a ValidatedPayload) -> Option<Self> {
        match payload {
            ValidatedPayload::SchemaChange(schema) => Some(Self {
                body: &schema.body,
                mapping: None,
            }),
            ValidatedPayload::Mapping(mapping) => Some(Self {
                body: &mapping.body,
                mapping: Some(mapping),
            }),
            _ => None,
        }
    }

    fn is_gap(self, schema: Option<&looklab_schema::ControlSchema>) -> bool {
        match self.mapping {
            None => schema.is_none(),
            Some(mapping) => schema.is_some_and(|schema| {
                schema.epochs.is_empty()
                    || schema.epochs.iter().any(|epoch| {
                        epoch.id == mapping.epoch
                            && epoch.firmware.from == mapping.firmware_from
                            && mapping
                                .firmware_to
                                .as_ref()
                                .is_none_or(|to| &epoch.firmware.to == to)
                            && !epoch.native_sims.iter().any(|sim| {
                                sim.key == mapping.sim_key || sim.makernote == mapping.makernote
                            })
                    })
            }),
        }
    }

    async fn outside_calibration(self, conn: &mut SqliteConnection) -> Result<bool, ProposalError> {
        Ok(
            crate::model_store::body_calibration_lanes(conn, self.body, true)
                .await
                .map_err(|error| ProposalError::Storage(error.to_string()))?
                .is_empty(),
        )
    }
}

async fn apply_experimental(
    state: &AppState,
    credential: &CredentialId,
    proposal: &ProposalId,
    validated: &ValidatedPayload,
    payload: &str,
) -> Result<bool, ProposalError> {
    let scope = SettingsScope::of(validated).ok_or(ProposalError::Corrupt)?;
    let _guard = lock_snapshot(state).await?;
    let (eligible, creates_epoch) = {
        let bodies = state.bodies.read().await;
        let schema = bodies.get(scope.body).map(|record| &record.schema);
        (
            scope.is_gap(schema),
            scope.mapping.is_some() && schema.is_some_and(|schema| schema.epochs.is_empty()),
        )
    };
    if !eligible
        || !scope
            .outside_calibration(&mut *state.db.acquire().await?)
            .await?
    {
        return Ok(false);
    }
    let prepared = match prepare_snapshot(
        state,
        SnapshotEdit::Proposal {
            kind: validated.kind(),
            payload,
        },
        &[],
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(ProposalError::InvalidPayload(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    if crate::store::intake_blocked_conn(&mut tx, credential).await? {
        return Err(ProposalError::Blocked);
    }
    sqlx::query(
        "INSERT INTO experimental_proposals (proposal_id, body, epoch, sim_key, synthetic_epoch)
         VALUES (?1, ?2, ?3, ?4, ?5 OR EXISTS (
             SELECT 1 FROM experimental_proposals WHERE body = ?2 AND epoch = ?3 AND synthetic_epoch = 1
         ))",
    )
        .bind(proposal.as_str())
        .bind(scope.body.as_str())
        .bind(scope.mapping.map(|mapping| i64::from(mapping.epoch)))
        .bind(scope.mapping.map(|mapping| mapping.sim_key.as_str()))
        .bind(creates_epoch)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE proposals SET publication = 'pending', published_version = ?, published_hash = ? WHERE id = ?")
        .bind(i64::try_from(prepared.version).map_err(|_| ProposalError::Corrupt)?)
        .bind(&prepared.content_hash)
        .bind(proposal.as_str())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    publish_prepared(state, proposal, &prepared).await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM experimental_proposals WHERE proposal_id = ? AND active = 1)",
    )
    .bind(proposal.as_str())
    .fetch_one(&state.db)
    .await?)
}

pub(crate) async fn experimental_for_body(
    db: &SqlitePool,
    body: &looklab_schema::BodyId,
) -> Result<Vec<looklab_schema::ProposalRef>, ProposalError> {
    sqlx::query_scalar::<_, String>(
        "SELECT e.proposal_id FROM experimental_proposals e JOIN proposals p ON p.id = e.proposal_id
         WHERE e.body = ? AND e.active = 1 ORDER BY p.created_at, p.id",
    )
    .bind(body.as_str())
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|id| id.try_into().map_err(|_| ProposalError::Corrupt))
    .collect()
}

struct PendingProposal<'a> {
    id: &'a ProposalId,
    credential: Option<&'a CredentialId>,
    kind: ProposalKind,
    payload: &'a str,
    summary: &'a str,
    evidence: &'a str,
    created_at: i64,
    round_trip: Option<&'a str>,
}

async fn insert_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    proposal: PendingProposal<'_>,
) -> Result<(), ProposalError> {
    sqlx::query(
        "INSERT INTO proposals
         (id, credential_id, type, payload, human_summary, evidence, status, created_at,
          round_trip_report)
         VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(proposal.id.as_str())
    .bind(proposal.credential.map(CredentialId::as_str))
    .bind(proposal.kind.as_str())
    .bind(proposal.payload)
    .bind(proposal.summary)
    .bind(proposal.evidence)
    .bind(proposal.created_at)
    .bind(proposal.round_trip)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_lut_upload(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    proposal: &ProposalId,
    sha256: &[u8; 32],
    credential: Option<&CredentialId>,
    file: &str,
    size: i64,
    created_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO lut_uploads
         (proposal_id, sha256, credential_id, file, size, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(proposal.as_str())
    .bind(sha256.as_slice())
    .bind(credential.map(CredentialId::as_str))
    .bind(file)
    .bind(size)
    .bind(created_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn lut_import_job(proposal: &ProposalId) -> admin::DecisionJob {
    admin::DecisionJob {
        kind: crate::store::JobKind::LutImport,
        payload: serde_json::json!({ "proposal_id": proposal.as_str() }).to_string(),
    }
}

/// A custom look the offline operator CLI admits.
#[derive(Debug, Clone)]
pub struct LutAdmission {
    pub proposal: LutLookProposal,
    pub cube: Vec<u8>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct AdmittedLut {
    pub proposal: ProposalId,
    pub look: LookId,
}

/// Stores an operator's LUT admission and its approval in one transaction.
///
/// # Errors
/// A proposal the schema rejects, cube bytes that do not match it, a base that
/// is not released, a conflicting link, or an invalid reason.
pub async fn admit_lut(
    db: &SqlitePool,
    blobs: &crate::blob::FsBlobStore,
    admission: LutAdmission,
) -> Result<AdmittedLut, ProposalError> {
    let reason = admin::normalize_reason(&admission.reason)?;
    let payload = encode_proposal(&admission.proposal)
        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
    let validated = validate_proposal(ProposalKind::LutLook, &payload)
        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
    let ValidatedPayload::LutLook(look) = &validated else {
        return Err(ProposalError::Corrupt);
    };
    verify_lut_bytes(&look.lut, &admission.cube)?;
    lut_base_admissible(db, blobs, &look.encoding).await?;
    let summary = validated.summary().text();
    let id = ProposalId::new();
    let created_at = now_unix();
    let sha256 = *look.lut.sha256.as_bytes();
    let file = look.lut.file.clone();
    let size = i64::try_from(look.lut.size).map_err(|_| ProposalError::Corrupt)?;
    let admitted_look = look.look.clone();
    let pending = PendingProposal {
        id: &id,
        credential: None,
        kind: ProposalKind::LutLook,
        payload: payload.as_str(),
        summary: summary.as_str(),
        evidence: "[]",
        created_at,
        round_trip: None,
    };
    let store = blobs.clone();
    let bytes = admission.cube;
    let hash = BlobHash::from_bytes(sha256);
    let attempt = BlobAttemptId::new();
    crate::store::stage_blobs(
        db,
        &attempt,
        &[sha256],
        created_at + crate::store::STAGED_TTL_SECONDS,
    )
    .await?;
    let result = async {
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        if !crate::store::reservation_live(&mut tx, &attempt, 1).await? {
            return Err(ProposalError::Snapshot(
                "the LUT upload reservation expired".to_owned(),
            ));
        }
        if lut_look_conflict_tx(&mut tx, look.look.as_str()).await? {
            return Err(ProposalError::InvalidPayload(
                "the look link already has published versions or an open proposal; propose a different name"
                    .to_owned(),
            ));
        }
        insert_pending(&mut tx, pending).await?;
        let (mut tx, ()) = crate::blob::write_guarded(tx, move || ((), store.put(hash, &bytes)))
            .await
            .map_err(|error| ProposalError::Storage(error.to_string()))?;
        insert_lut_upload(&mut tx, &id, &sha256, None, &file, size, created_at).await?;
        admin::decide_recording_job_in(
            &mut tx,
            Actor::Cli,
            &id,
            ModDecision::Approve,
            &reason,
            None,
            Some(lut_import_job(&id)),
        )
        .await?;
        crate::store::clear_staged(&mut tx, &attempt).await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = crate::store::abandon_staged(db, &attempt).await;
    }
    result?;
    Ok(AdmittedLut {
        proposal: id,
        look: admitted_look,
    })
}

pub async fn view(db: &SqlitePool, proposal: &ProposalId) -> Result<ProposalView, ProposalError> {
    Ok(stored_detail(db, proposal).await?.proposal)
}

/// The proposal page. An open range proposal also states what each decision does, and a range
/// proposal lists the camera's firmware release notes.
pub async fn detail(
    state: &AppState,
    proposal: &ProposalId,
) -> Result<looklab_schema::ProposalDetailView, ProposalError> {
    let mut detail = stored_detail(&state.db, proposal).await?;
    if detail.proposal.kind != ProposalKind::EpochRange {
        return Ok(detail);
    }
    let payload: String = sqlx::query_scalar("SELECT payload FROM proposals WHERE id = ?")
        .bind(proposal.as_str())
        .fetch_one(&state.db)
        .await?;
    let Ok(ValidatedPayload::EpochRange(range)) =
        validate_proposal(ProposalKind::EpochRange, &payload)
    else {
        return Err(ProposalError::Corrupt);
    };
    if detail.proposal.status.is_open() {
        let consequences = epoch_range_consequences(
            state,
            &range,
            admin::provisional_versions(&detail.proposal.evidence),
        )
        .await?;
        detail.proposal.summary.details.extend(consequences);
    }
    detail
        .proposal
        .evidence
        .extend(firmware_documentation(&state.manuals, &range.body));
    Ok(detail)
}

async fn stored_detail(
    db: &SqlitePool,
    proposal: &ProposalId,
) -> Result<looklab_schema::ProposalDetailView, ProposalError> {
    #[derive(sqlx::FromRow)]
    struct DetailRow {
        kind: String,
        payload: String,
        evidence: String,
        status: String,
        created_at: i64,
        human_summary: String,
        corrected: bool,
        experimental: bool,
    }
    let row: Option<DetailRow> = sqlx::query_as(
        "SELECT type AS kind, COALESCE(CASE WHEN publication = 'published' THEN corrected_payload END, payload) AS payload,
            evidence, status, created_at, human_summary,
            COALESCE(publication = 'published' AND corrected_payload IS NOT NULL, 0) AS corrected,
            EXISTS (SELECT 1 FROM experimental_proposals e WHERE e.proposal_id = proposals.id AND e.active = 1) AS experimental
         FROM proposals WHERE id = ?",
    )
    .bind(proposal.as_str())
    .fetch_optional(db)
    .await?;
    let Some(DetailRow {
        kind,
        payload,
        evidence,
        status,
        created_at,
        human_summary,
        corrected,
        experimental,
    }) = row
    else {
        return Err(ProposalError::UnknownProposal);
    };
    let kind = kind
        .parse::<ProposalKind>()
        .map_err(|_| ProposalError::Corrupt)?;
    let status = ProposalStatus::parse(&status).ok_or(ProposalError::Corrupt)?;
    let (summary, confirmation) = match validate_proposal(kind, &payload) {
        Ok(validated) => {
            let summary = if kind == ProposalKind::SchemaChange
                && !corrected
                && human_summary
                    .lines()
                    .any(|line| line.starts_with("Nominal exposure offset · "))
            {
                let mut lines = human_summary.lines();
                ProposalSummary::with_details(
                    lines.next().unwrap_or_default(),
                    lines.map(str::to_owned).collect(),
                )
            } else {
                looklab_schema::schema_proposal_summary(&validated, None, &payload)
            };
            (summary, validated.confirmation())
        }
        Err(_) if status == ProposalStatus::Rejected => (
            ProposalSummary::new(human_summary),
            looklab_schema::ProposalConfirmation::Unavailable,
        ),
        Err(_) => return Err(ProposalError::Corrupt),
    };
    let import = if kind == ProposalKind::LutLook && status == ProposalStatus::Approved {
        Some(import_state(db, proposal).await?)
    } else {
        None
    };
    Ok(looklab_schema::ProposalDetailView {
        proposal: ProposalView {
            id: proposal
                .as_str()
                .try_into()
                .map_err(|_| ProposalError::Corrupt)?,
            kind,
            summary,
            status,
            experimental,
            evidence: serde_json::from_str(&evidence).map_err(|_| ProposalError::Corrupt)?,
            created_at,
            import,
        },
        confirmation,
    })
}

/// What approving and rejecting an open `epoch_range` proposal would do, in plain words for the
/// reviewer (docs/05, firmware outside the recorded ranges). It states consequences only.
async fn epoch_range_consequences(
    state: &AppState,
    range: &looklab_schema::EpochRangeProposal,
    versions: &[looklab_schema::FirmwareVersion],
) -> Result<Vec<String>, ProposalError> {
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT c.firmware_version FROM contributions c
         WHERE c.body_id = ? AND c.status != 'withdrawn'
           AND NOT EXISTS (SELECT 1 FROM contribution_rejections r WHERE r.contribution_id = c.id)",
    )
    .bind(range.body.as_str())
    .fetch_all(&state.db)
    .await?;
    let photos = stored
        .iter()
        .filter(|firmware| {
            firmware
                .parse::<looklab_schema::FirmwareVersion>()
                .is_ok_and(|version| versions.contains(&version))
        })
        .count();
    let listed = versions
        .iter()
        .map(looklab_schema::FirmwareVersion::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let photos_text = if photos == 1 {
        "1 photo".to_owned()
    } else {
        format!("{photos} photos")
    };
    let body = range.body.as_str();
    let mut lines = vec![format!(
        "Covers {photos_text} of {body} at firmware {listed}, placed in epoch {} provisionally.",
        range.epoch
    )];
    let mut conn = state.db.acquire().await?;
    let gauge = admin::current_component_designation(
        &mut conn,
        &looklab_upload::BodyId::new(body).map_err(|_| ProposalError::Corrupt)?,
    )
    .await?
    .is_some_and(|designation| designation.reference.body.as_str() == body);
    drop(conn);
    if gauge {
        lines.push(format!(
            "{body} is the gauge reference camera, so these are its reference captures."
        ));
    }
    lines.push(format!(
        "Approving widens epoch {} to firmware {}–{}; no photo or fit moves.",
        range.epoch,
        range.firmware_from.as_str(),
        range.firmware_to.as_str()
    ));
    let bodies = state.bodies.read().await;
    let declared = bodies
        .get(&looklab_upload::BodyId::new(body).map_err(|_| ProposalError::Corrupt)?)
        .and_then(|record| {
            let next = record.schema.epochs.iter().map(|epoch| epoch.id).max()?;
            let epoch = record
                .schema
                .epochs
                .iter()
                .find(|epoch| epoch.id == range.epoch)?;
            Some((epoch.firmware.clone(), next))
        });
    drop(bodies);
    if let Some((declared, mut next)) = declared {
        let sides: Vec<String> = [
            versions
                .iter()
                .filter(|version| **version < declared.from)
                .collect::<Vec<_>>(),
            versions
                .iter()
                .filter(|version| **version > declared.to)
                .collect(),
        ]
        .into_iter()
        .filter_map(|side| {
            let (from, to) = (side.iter().min()?, side.iter().max()?);
            next += 1;
            Some(format!(
                "epoch {next} for firmware {}–{}",
                from.as_str(),
                to.as_str()
            ))
        })
        .collect();
        lines.push(format!(
            "Rejecting creates {}, moves these {photos_text} into it and queues every fit that used them.",
            sides.join(" and ")
        ));
    }
    Ok(lines)
}

/// The camera's firmware release notes from its documentation record, shown on a range
/// proposal as documentation evidence.
fn firmware_documentation(
    manuals: &crate::manuals::Manuals,
    body: &looklab_schema::BodyId,
) -> Vec<Evidence> {
    manuals
        .camera(body)
        .map(|camera| {
            camera
                .sources
                .iter()
                .filter(|source| source.kind == looklab_schema::SourceKind::FirmwareNotes)
                .map(|source| Evidence::Documentation {
                    title: source.title.clone(),
                    url: source.url.as_str().to_owned(),
                    edition: source.edition.clone(),
                    firmware_scope: source.firmware_scope.as_str().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn import_state(
    db: &SqlitePool,
    proposal: &ProposalId,
) -> Result<ProposalImportState, ProposalError> {
    let imported: Option<(String, i64)> =
        sqlx::query_as("SELECT look, version FROM lut_imports WHERE proposal_id = ?")
            .bind(proposal.as_str())
            .fetch_optional(db)
            .await?;
    if let Some((look, version)) = imported {
        return Ok(ProposalImportState::Published {
            look: LookId::new(&look).map_err(|_| ProposalError::Corrupt)?,
            version: u32::try_from(version).map_err(|_| ProposalError::Corrupt)?,
        });
    }
    let failure: Option<String> =
        sqlx::query_scalar("SELECT reason FROM lut_import_failures WHERE proposal_id = ?")
            .bind(proposal.as_str())
            .fetch_optional(db)
            .await?;
    if let Some(reason) = failure {
        return Ok(ProposalImportState::Failed { reason });
    }
    let job: Option<String> = sqlx::query_scalar(
        "SELECT status FROM jobs WHERE kind = 'lut_import'
           AND json_extract(payload, '$.proposal_id') = ?
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(proposal.as_str())
    .fetch_optional(db)
    .await?;
    Ok(
        match job.as_deref().and_then(crate::store::JobStatus::parse) {
            Some(crate::store::JobStatus::Queued) => ProposalImportState::Queued,
            Some(crate::store::JobStatus::Running) => ProposalImportState::Running,
            Some(crate::store::JobStatus::Done) => ProposalImportState::Failed {
                reason: "the import produced no version".to_owned(),
            },
            Some(crate::store::JobStatus::Failed) => ProposalImportState::Failed {
                reason: "the import job failed".to_owned(),
            },
            None => ProposalImportState::Failed {
                reason: "the import was not queued".to_owned(),
            },
        },
    )
}

pub async fn confirm(
    db: &SqlitePool,
    credential: &CredentialId,
    proposal: &ProposalId,
    tags: Vec<LabeledTag>,
) -> Result<ProposalView, ProposalError> {
    validate_confirmation(&tags)
        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
    let result = async {
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        if crate::store::intake_blocked_conn(&mut tx, credential).await? {
            return Err(ProposalError::Blocked);
        }
        let (kind, payload, status, evidence): (String, String, String, String) =
            sqlx::query_as("SELECT type, payload, status, evidence FROM proposals WHERE id = ?")
                .bind(proposal.as_str())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(ProposalError::UnknownProposal)?;
        let status = ProposalStatus::parse(&status).ok_or(ProposalError::Corrupt)?;
        if !status.is_open() {
            return Err(ProposalError::Closed);
        }
        let kind = kind
            .parse::<ProposalKind>()
            .map_err(|_| ProposalError::Corrupt)?;
        let validated = validate_proposal(kind, &payload).map_err(|_| ProposalError::Corrupt)?;
        if validated.confirmation() != looklab_schema::ProposalConfirmation::CameraMenu {
            return Err(ProposalError::InvalidPayload(
                "This proposal has no camera menu to confirm.".to_owned(),
            ));
        }
        let handle: Option<String> =
            sqlx::query_scalar("SELECT display_handle FROM credentials WHERE id = ?")
                .bind(credential.as_str())
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        let mut evidence: Vec<Evidence> =
            serde_json::from_str(&evidence).map_err(|_| ProposalError::Corrupt)?;
        evidence.push(Evidence::Confirmation {
            author: handle,
            tags,
            recorded_at: rfc3339(now_unix()),
        });
        let evidence_json = serde_json::to_string(&evidence).map_err(|_| ProposalError::Corrupt)?;
        sqlx::query("UPDATE proposals SET evidence = ? WHERE id = ?")
            .bind(&evidence_json)
            .bind(proposal.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    result?;
    view(db, proposal).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageAuthor {
    Proposer,
    Moderator,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModProposal {
    pub proposal: ProposalView,
    pub payload: String,
    pub thread: Vec<ProposalMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round_trip: Option<RoundTripReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProposalMessage {
    pub author: MessageAuthor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub body: String,
    pub created_at: i64,
}

pub async fn post_message(
    db: &SqlitePool,
    credential: &CredentialId,
    proposal: &ProposalId,
    author: MessageAuthor,
    body: &str,
) -> Result<(), ProposalError> {
    let body = body.trim();
    if body.is_empty() || body.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ProposalError::InvalidPayload(
            "a message between 1 and 2000 characters".to_owned(),
        ));
    }
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT credential_id, status FROM proposals WHERE id = ?")
            .bind(proposal.as_str())
            .fetch_optional(db)
            .await?;
    let Some((proposer, status)) = row else {
        return Err(ProposalError::UnknownProposal);
    };
    if !ProposalStatus::parse(&status)
        .ok_or(ProposalError::Corrupt)?
        .is_open()
    {
        return Err(ProposalError::Closed);
    }
    if author == MessageAuthor::Proposer && proposer != credential.as_str() {
        return Err(ProposalError::UnknownProposal);
    }
    sqlx::query(
        "INSERT INTO proposal_messages
         (id, proposal_id, author, author_credential, body, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(ProposalMessageId::new().as_str())
    .bind(proposal.as_str())
    .bind(author_name(author))
    .bind(credential.as_str())
    .bind(body)
    .bind(now_unix())
    .execute(db)
    .await?;
    Ok(())
}

fn author_name(author: MessageAuthor) -> &'static str {
    match author {
        MessageAuthor::Proposer => "proposer",
        MessageAuthor::Moderator => "moderator",
    }
}

fn parse_author(value: &str) -> Result<MessageAuthor, ProposalError> {
    match value {
        "proposer" => Ok(MessageAuthor::Proposer),
        "moderator" => Ok(MessageAuthor::Moderator),
        _ => Err(ProposalError::Corrupt),
    }
}

pub async fn proposer_thread(
    db: &SqlitePool,
    credential: &CredentialId,
    proposal: &ProposalId,
) -> Result<Vec<ProposalMessage>, ProposalError> {
    let owner: Option<String> =
        sqlx::query_scalar("SELECT credential_id FROM proposals WHERE id = ?")
            .bind(proposal.as_str())
            .fetch_optional(db)
            .await?;
    if owner.as_deref() != Some(credential.as_str()) {
        return Err(ProposalError::UnknownProposal);
    }
    thread(db, proposal).await
}

async fn thread(
    db: &SqlitePool,
    proposal: &ProposalId,
) -> Result<Vec<ProposalMessage>, ProposalError> {
    let rows = sqlx::query(
        "SELECT m.author, m.body, m.created_at, c.display_handle
         FROM proposal_messages m
         JOIN credentials c ON c.id = m.author_credential
         WHERE m.proposal_id = ? ORDER BY m.created_at, m.rowid",
    )
    .bind(proposal.as_str())
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(ProposalMessage {
                author: parse_author(row.get::<String, _>("author").as_str())?,
                handle: row.get("display_handle"),
                body: row.get("body"),
                created_at: row.get("created_at"),
            })
        })
        .collect()
}

pub async fn moderator_view(
    db: &SqlitePool,
    proposal: &ProposalId,
) -> Result<ModProposal, ProposalError> {
    let view = view(db, proposal).await?;
    let payload: String = sqlx::query_scalar("SELECT payload FROM proposals WHERE id = ?")
        .bind(proposal.as_str())
        .fetch_optional(db)
        .await?
        .ok_or(ProposalError::UnknownProposal)?;
    let thread = thread(db, proposal).await?;
    let round_trip: Option<String> =
        sqlx::query_scalar("SELECT round_trip_report FROM proposals WHERE id = ?")
            .bind(proposal.as_str())
            .fetch_optional(db)
            .await?
            .flatten();
    let round_trip = match round_trip {
        Some(json) => Some(serde_json::from_str(&json).map_err(|_| ProposalError::Corrupt)?),
        None => None,
    };
    Ok(ModProposal {
        proposal: view,
        payload,
        thread,
        round_trip,
    })
}

pub async fn fixture_manifest(db: &SqlitePool) -> Result<String, ProposalError> {
    let donations = approved_donations(db).await?;
    let published: Vec<FixtureDonation> = donations.iter().map(published_donation).collect();
    Ok(fixture_manifest_toml(&published))
}

fn published_donation(donation: &FixtureDonation) -> FixtureDonation {
    let mut published = donation.clone();
    if published.source.is_some() {
        published.placement = Placement::Lfs;
        published.source = None;
    }
    published
}

async fn approved_donations(db: &SqlitePool) -> Result<Vec<FixtureDonation>, ProposalError> {
    let rows = sqlx::query(
        "SELECT evidence FROM proposals WHERE status = 'approved' ORDER BY created_at, id",
    )
    .fetch_all(db)
    .await?;
    let mut donations = Vec::new();
    for row in rows {
        let evidence: Vec<Evidence> =
            serde_json::from_str(row.get::<String, _>("evidence").as_str())
                .map_err(|_| ProposalError::Corrupt)?;
        donations.extend(evidence_donations(&evidence));
    }
    Ok(donations)
}

fn evidence_donations(evidence: &[Evidence]) -> Vec<FixtureDonation> {
    evidence
        .iter()
        .filter_map(|item| match item {
            Evidence::Fixture { donation } => Some(donation.clone()),
            Evidence::Confirmation { .. }
            | Evidence::Worker { .. }
            | Evidence::ProvisionalFirmware { .. }
            | Evidence::Documentation { .. } => None,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotRecord {
    pub version: u64,
    pub content_hash: String,
    pub files: usize,
}

struct PreparedSnapshot {
    version: u64,
    content_hash: String,
    input_version: Option<u64>,
    input_hash: Option<String>,
    files: usize,
    staging: PathBuf,
    target: PathBuf,
}

impl PreparedSnapshot {
    fn record(&self) -> SnapshotRecord {
        SnapshotRecord {
            version: self.version,
            content_hash: self.content_hash.clone(),
            files: self.files,
        }
    }
}

#[derive(Serialize)]
pub struct RegisteredBody {
    pub proposal: ProposalId,
    pub snapshot: SnapshotRecord,
    pub missing: Vec<String>,
    pub transform: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct AutomaticRegistration {
    body: looklab_schema::BodyId,
    #[serde(deserialize_with = "deserialize_proposal_id")]
    proposal: ProposalId,
    manual_digest: Option<Sha256Hex>,
    schema: String,
    transform: Option<String>,
    missing: Vec<String>,
    snapshot_version: CommunitySnapshotVersion,
}

fn deserialize_proposal_id<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<ProposalId, D::Error> {
    ProposalId::try_from(String::deserialize(input)?).map_err(serde::de::Error::custom)
}

/// Uses the registration path without running server startup jobs.
pub async fn register_body_offline(
    config: crate::Config,
    id: &looklab_schema::BodyId,
) -> Result<RegisteredBody, ProposalError> {
    let state = AppState::open(config)
        .await
        .map_err(|error| ProposalError::Storage(error.to_string()))?;
    register_body(&state, id).await
}

pub async fn register_body(
    state: &AppState,
    id: &looklab_schema::BodyId,
) -> Result<RegisteredBody, ProposalError> {
    let _guard = lock_snapshot(state).await?;
    if rejected_body_proposal(&mut *state.db.acquire().await?, id)
        .await?
        .is_some()
    {
        return Err(ProposalError::Closed);
    }
    let camera = state
        .manuals
        .camera(id)
        .ok_or_else(|| ProposalError::InvalidPayload(format!("{id}: no manual catalog record")))?;
    let draft = crate::body_draft::derive(camera)
        .map_err(|error| ProposalError::InvalidPayload(error.to_string()))?;
    let pending = PendingRegistration::prepare(state, id, draft).await?;
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    pending.record(&mut tx, None).await?;
    tx.commit().await?;
    pending.publish(state).await?;
    Ok(RegisteredBody {
        proposal: pending.registration.proposal.clone(),
        snapshot: pending.prepared.record(),
        missing: pending.registration.missing.clone(),
        transform: pending.registration.transform.clone(),
    })
}

/// Serialize intake against local snapshot changes without making a read of
/// the active authority depend on a pending publication succeeding.
pub(crate) struct SnapshotGuard {
    _lock: MutexGuard<'static, ()>,
}

impl SnapshotGuard {
    pub(crate) async fn acquire() -> Self {
        Self {
            _lock: SNAPSHOT_LOCK.lock().await,
        }
    }

    /// A new registration or review must finish earlier pending snapshots
    /// before preparing a successor.
    pub(crate) async fn settle_pending(&self, state: &AppState) -> Result<(), ProposalError> {
        publish_pending_locked(state).await
    }
}

async fn lock_snapshot(state: &AppState) -> Result<SnapshotGuard, ProposalError> {
    let guard = SnapshotGuard::acquire().await;
    guard.settle_pending(state).await?;
    Ok(guard)
}

pub(crate) struct PendingRegistration {
    prepared: PreparedSnapshot,
    registration: AutomaticRegistration,
    body_yaml: String,
}

impl PendingRegistration {
    pub(crate) async fn prepare(
        state: &AppState,
        id: &looklab_schema::BodyId,
        draft: crate::body_draft::BodyDraft,
    ) -> Result<Self, ProposalError> {
        let prepared = prepare_snapshot(
            state,
            SnapshotEdit::Register {
                body: &draft.body,
                schema: &draft.schema,
            },
            &[],
        )
        .await?;
        Ok(Self {
            registration: AutomaticRegistration {
                body: id.clone(),
                proposal: ProposalId::new(),
                manual_digest: draft.manual_digest,
                schema: draft.schema,
                transform: draft.transform,
                missing: draft.missing,
                snapshot_version: CommunitySnapshotVersion::new(prepared.version),
            },
            prepared,
            body_yaml: draft.body,
        })
    }

    pub(crate) fn version(&self) -> CommunitySnapshotVersion {
        self.registration.snapshot_version
    }

    pub(crate) async fn record(
        &self,
        tx: &mut SqliteConnection,
        first_upload: Option<&ContributionId>,
    ) -> Result<(), ProposalError> {
        let registration = &self.registration;
        let id = &registration.body;
        let summary = if registration.missing.is_empty() {
            format!("Automatically registered {id}")
        } else {
            format!(
                "Automatically registered {id}. Missing: {}",
                registration.missing.join("; ")
            )
        };
        sqlx::query(
            "INSERT INTO proposals
             (id, origin, type, payload, human_summary, status, created_at,
              publication, published_version, published_hash)
             VALUES (?, 'worker', 'body', ?, ?, 'pending', ?, 'pending', ?, ?)",
        )
        .bind(registration.proposal.as_str())
        .bind(&self.body_yaml)
        .bind(summary)
        .bind(now_unix())
        .bind(i64::try_from(self.prepared.version).map_err(|_| ProposalError::Corrupt)?)
        .bind(&self.prepared.content_hash)
        .execute(&mut *tx)
        .await?;
        let mut event = serde_json::to_value(registration).map_err(|_| ProposalError::Corrupt)?;
        event["event"] = serde_json::json!("body_auto_registered");
        event["actor"] = serde_json::json!("system");
        event["snapshot_hash"] = serde_json::json!(&self.prepared.content_hash);
        if let Some(contribution) = first_upload {
            sqlx::query("INSERT INTO body_first_uploads (body, contribution_id) VALUES (?, ?)")
                .bind(id.as_str())
                .bind(contribution.as_str())
                .execute(&mut *tx)
                .await?;
        }
        crate::audit::insert(tx, crate::audit::AuditKind::BodyAutoRegistered, &event).await?;
        Ok(())
    }

    pub(crate) async fn publish(&self, state: &AppState) -> Result<(), ProposalError> {
        publish_prepared(state, &self.registration.proposal, &self.prepared).await
    }
}

pub(crate) async fn registration_version(
    db: &SqlitePool,
    id: &looklab_schema::BodyId,
) -> Result<Option<CommunitySnapshotVersion>, ProposalError> {
    let version: Option<i64> = sqlx::query_scalar(
        "SELECT json_extract(payload, '$.snapshot_version') FROM audit_log
         WHERE type = ? AND json_extract(payload, '$.body') = ?",
    )
    .bind(crate::audit::AuditKind::BodyAutoRegistered.as_str())
    .bind(id.as_str())
    .fetch_optional(db)
    .await?;
    version
        .map(|v| u64::try_from(v).map(CommunitySnapshotVersion::new))
        .transpose()
        .map_err(|_| ProposalError::Corrupt)
}

pub(crate) async fn rejected_body_proposal(
    conn: &mut SqliteConnection,
    id: &looklab_schema::BodyId,
) -> Result<Option<ProposalId>, ProposalError> {
    let proposal: Option<String> = sqlx::query_scalar(
        "SELECT p.id FROM audit_log a JOIN proposals p
         ON p.id = json_extract(a.payload, '$.proposal')
         WHERE a.type = ? AND json_extract(a.payload, '$.body') = ? AND p.status = 'rejected'",
    )
    .bind(crate::audit::AuditKind::BodyAutoRegistered.as_str())
    .bind(id.as_str())
    .fetch_optional(conn)
    .await?;
    proposal
        .map(ProposalId::try_from)
        .transpose()
        .map_err(|_| ProposalError::Corrupt)
}

async fn automatic_registration(
    db: &SqlitePool,
    proposal: &ProposalId,
) -> Result<Option<AutomaticRegistration>, ProposalError> {
    let event: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM audit_log WHERE type = ? AND json_extract(payload, '$.proposal') = ?",
    )
    .bind(crate::audit::AuditKind::BodyAutoRegistered.as_str())
    .bind(proposal.as_str())
    .fetch_optional(db)
    .await?;
    event
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ProposalError::Corrupt)
}

enum SnapshotEdit<'a> {
    Proposal {
        kind: ProposalKind,
        payload: &'a str,
    },
    Register {
        body: &'a str,
        schema: &'a str,
    },
    Reject(&'a looklab_schema::BodyId),
    /// A rejected `EpochRange`: its provisional versions become their own epoch.
    SplitProvisional {
        body: &'a looklab_schema::BodyId,
        epoch: u32,
        versions: &'a [looklab_schema::FirmwareVersion],
    },
    ReviewSettings {
        scope: SettingsScope<'a>,
        synthetic_epoch: bool,
        correction: Option<&'a str>,
    },
    Unchanged,
}

impl<'a> SnapshotEdit<'a> {
    fn pending(
        kind: ProposalKind,
        payload: &'a str,
        status: ProposalStatus,
        automatic: Option<&'a AutomaticRegistration>,
    ) -> Self {
        match (automatic, status) {
            (Some(auto), ProposalStatus::Rejected) => Self::Reject(&auto.body),
            (Some(auto), ProposalStatus::Pending | ProposalStatus::NeedsInfo) => Self::Register {
                body: payload,
                schema: &auto.schema,
            },
            _ => Self::Proposal { kind, payload },
        }
    }
}

pub(crate) async fn record_review(
    state: &AppState,
    actor: Actor,
    proposal: &ProposalId,
    decision: ModDecision,
    reason: &str,
    correction: Option<&str>,
) -> Result<Option<SnapshotRecord>, ProposalError> {
    let _guard = lock_snapshot(state).await?;
    let row: Option<(String, String, String, Option<bool>)> = sqlx::query_as(
        "SELECT p.type, p.payload, p.evidence, e.synthetic_epoch
         FROM proposals p LEFT JOIN experimental_proposals e ON e.proposal_id = p.id WHERE p.id = ?",
    )
    .bind(proposal.as_str())
    .fetch_optional(&state.db)
    .await?;
    let Some((kind, payload, evidence, experimental_epoch)) = row else {
        return Err(ProposalError::UnknownProposal);
    };
    let kind = kind
        .parse::<ProposalKind>()
        .map_err(|_| ProposalError::Corrupt)?;
    let experimental = experimental_epoch.is_some();
    if let Some(correction) = correction {
        let original = validate_proposal(kind, &payload).map_err(|_| ProposalError::Corrupt)?;
        let replacement = validate_proposal(kind, correction)
            .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
        let original = SettingsScope::of(&original);
        let replacement = SettingsScope::of(&replacement);
        if !experimental
            || decision != ModDecision::Approve
            || !original
                .zip(replacement)
                .is_some_and(|(original, replacement)| {
                    original.body == replacement.body
                        && original
                            .mapping
                            .zip(replacement.mapping)
                            .is_none_or(|(old, new)| {
                                old.epoch == new.epoch || experimental_epoch == Some(true)
                            })
                })
        {
            return Err(ProposalError::InvalidPayload(
                "a correction must approve an experimental proposal for the same settings entry"
                    .to_owned(),
            ));
        }
    }
    if decision == ModDecision::Approve && kind == ProposalKind::LutLook {
        admin::decide_recording_job(
            &state.db,
            actor,
            proposal,
            decision,
            reason,
            None,
            Some(lut_import_job(proposal)),
        )
        .await?;
        return Ok(None);
    }
    if decision == ModDecision::Reject
        && kind == ProposalKind::Body
        && let Some(auto) = automatic_registration(&state.db, proposal).await?
    {
        let prepared = prepare_snapshot(state, SnapshotEdit::Reject(&auto.body), &[]).await?;
        admin::decide_recording(
            &state.db,
            actor,
            proposal,
            decision,
            reason,
            Some(admin::Publication {
                version: prepared.version,
                content_hash: &prepared.content_hash,
            }),
        )
        .await?;
        publish_prepared(state, proposal, &prepared).await?;
        return Ok(Some(prepared.record()));
    }
    // A range extension is approved by rewriting the range and rejected by splitting its
    // provisional versions into their own epoch; both publish, so the activation rebinds the
    // photos and repairs the fits that used them (docs/03, epoch map).
    if kind == ProposalKind::EpochRange && decision != ModDecision::RequestInfo {
        let Ok(ValidatedPayload::EpochRange(range)) = validate_proposal(kind, &payload) else {
            return Err(ProposalError::Corrupt);
        };
        let covered: Vec<Evidence> =
            serde_json::from_str(&evidence).map_err(|_| ProposalError::Corrupt)?;
        let edit = if decision == ModDecision::Approve {
            SnapshotEdit::Proposal {
                kind,
                payload: &payload,
            }
        } else {
            SnapshotEdit::SplitProvisional {
                body: &range.body,
                epoch: range.epoch,
                versions: admin::provisional_versions(&covered),
            }
        };
        let prepared = prepare_snapshot(state, edit, &[]).await?;
        admin::decide_recording(
            &state.db,
            actor,
            proposal,
            decision,
            reason,
            Some(admin::Publication {
                version: prepared.version,
                content_hash: &prepared.content_hash,
            }),
        )
        .await?;
        publish_prepared(state, proposal, &prepared).await?;
        return Ok(Some(prepared.record()));
    }
    if (!experimental || decision == ModDecision::RequestInfo)
        && (decision != ModDecision::Approve || !kind.contributes_document())
    {
        admin::decide(&state.db, actor, proposal, decision, reason).await?;
        if decision == ModDecision::Reject && kind == ProposalKind::LutLook {
            release_lut_upload(state, proposal, &payload).await;
        }
        return Ok(None);
    }
    let evidence: Vec<Evidence> =
        serde_json::from_str(&evidence).map_err(|_| ProposalError::Corrupt)?;
    let validated = validate_proposal(kind, &payload).map_err(|_| ProposalError::Corrupt)?;
    let edit = match (experimental, decision, correction) {
        (true, ModDecision::Reject, _) | (true, ModDecision::Approve, Some(_)) => {
            SnapshotEdit::ReviewSettings {
                scope: SettingsScope::of(&validated).ok_or(ProposalError::Corrupt)?,
                synthetic_epoch: experimental_epoch.ok_or(ProposalError::Corrupt)?,
                correction,
            }
        }
        (true, ModDecision::Approve, None) => SnapshotEdit::Unchanged,
        _ => SnapshotEdit::Proposal {
            kind,
            payload: correction.unwrap_or(&payload),
        },
    };
    let donations = if decision == ModDecision::Approve {
        evidence_donations(&evidence)
    } else {
        Vec::new()
    };
    let prepared = prepare_snapshot(state, edit, &donations).await?;
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    if decision == ModDecision::Approve
        && let Some(scope) = SettingsScope::of(&validated)
    {
        guard_physical_settings(state, &mut tx, scope.body, &prepared).await?;
    }
    admin::decide_recording_job_in(
        &mut tx,
        actor,
        proposal,
        decision,
        reason,
        Some(admin::Publication {
            version: prepared.version,
            content_hash: &prepared.content_hash,
        }),
        None,
    )
    .await?;
    if let Some(correction) = correction {
        sqlx::query("UPDATE proposals SET corrected_payload = ? WHERE id = ?")
            .bind(correction)
            .bind(proposal.as_str())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    publish_prepared(state, proposal, &prepared).await?;
    Ok(Some(prepared.record()))
}

/// Scope-only mapping reviews can retain their historical provenance. A
/// physical lattice edit must not reinterpret an already retained receipt's
/// normalized indices, which are tied to its interpretation snapshot.
async fn guard_physical_settings(
    state: &AppState,
    conn: &mut SqliteConnection,
    body: &looklab_schema::BodyId,
    prepared: &PreparedSnapshot,
) -> Result<(), ProposalError> {
    let bodies = state.bodies.read().await;
    let Some(previous) = bodies.get(body) else {
        return Ok(());
    };
    let path = prepared.staging.join(schema_export_path(body));
    let document = std::fs::read_to_string(&path)
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    let proposed = looklab_schema::validate_control_schema(&document)
        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
        "SELECT id, firmware_version, COALESCE(schema_snapshot_version, community_snapshot_version),
                normalized_settings
         FROM contributions WHERE body_id = ? AND status IN ('accepted', 'pending')",
    )
    .bind(body.as_str())
    .fetch_all(conn)
    .await?;
    for (id, firmware, version, json) in rows {
        if crate::body_schema::same_physical_lattice(&previous.schema, &proposed, &firmware) {
            continue;
        }
        let version = CommunitySnapshotVersion::new(
            u64::try_from(version).map_err(|_| ProposalError::Corrupt)?,
        );
        let historical = bodies
            .at(version)
            .ok()
            .and_then(|records| records.get(body.as_str()));
        let settings: looklab_upload::ControlSettings =
            serde_json::from_str(&json).map_err(|_| ProposalError::Corrupt)?;
        if !historical.is_some_and(|record| {
            crate::body_schema::validate_physical_settings(
                &record.schema,
                &proposed,
                &firmware,
                &settings,
            )
            .is_ok()
        }) {
            let _ = std::fs::remove_dir_all(&prepared.staging);
            return Err(ProposalError::InvalidPayload(format!(
                "the physical control lattice would reinterpret retained receipt {id}; approval requires an explicit evidence migration"
            )));
        }
    }
    Ok(())
}

/// Drops a rejected proposal's upload and queues its file for deletion.
async fn release_lut_upload(state: &AppState, proposal: &ProposalId, payload: &str) {
    let Ok(ValidatedPayload::LutLook(proposal_payload)) =
        validate_proposal(ProposalKind::LutLook, payload)
    else {
        return;
    };
    let sha256 = *proposal_payload.lut.sha256.as_bytes();
    let Ok(mut tx) = state.db.begin_with("BEGIN IMMEDIATE").await else {
        return;
    };
    if sqlx::query("DELETE FROM lut_uploads WHERE proposal_id = ?")
        .bind(proposal.as_str())
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return;
    }
    let _ = sqlx::query(
        "INSERT INTO lut_blob_deletions (hash, queued_at) VALUES (?, ?)
         ON CONFLICT (hash) DO NOTHING",
    )
    .bind(sha256.as_slice())
    .bind(crate::db::now_unix())
    .execute(&mut *tx)
    .await;
    let _ = tx.commit().await;
}

/// # Errors
/// A database failure.
pub(crate) async fn migrate_legacy_lut_proposals(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, payload FROM proposals
         WHERE type = 'lut_look' AND status IN ('pending', 'needs_info', 'approved')",
    )
    .fetch_all(db)
    .await?;
    for (proposal, payload) in rows {
        if validate_proposal(ProposalKind::LutLook, &payload).is_ok() {
            continue;
        }
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let result = async {
            let updated = sqlx::query(
                "UPDATE proposals SET status = 'rejected'
                 WHERE id = ? AND status IN ('pending', 'needs_info', 'approved')",
            )
            .bind(&proposal)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if updated > 0 {
                let event = serde_json::json!({
                    "event": "proposal_legacy_rejected",
                    "actor": "system",
                    "proposal": proposal,
                    "reason": "the proposal predates LUT uploads and cannot be imported",
                });
                crate::audit::insert(
                    &mut tx,
                    crate::audit::AuditKind::ProposalLegacyRejected,
                    &event,
                )
                .await?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => tx.commit().await?,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error);
            }
        }
    }
    Ok(())
}

/// # Errors
/// A database failure.
pub async fn expire_stale_lut_uploads(db: &SqlitePool, cutoff: i64) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let stale: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM proposals
         WHERE type = 'lut_look' AND status IN ('pending', 'needs_info') AND created_at < ?",
    )
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;
    for (proposal,) in &stale {
        sqlx::query("UPDATE proposals SET status = 'rejected' WHERE id = ?")
            .bind(proposal)
            .execute(&mut *tx)
            .await?;
        let payload = serde_json::json!({
            "event": "proposal_expired",
            "actor": "system",
            "proposal": proposal,
            "reason": "unmoderated past retention",
        });
        crate::audit::insert(&mut tx, crate::audit::AuditKind::ProposalExpired, &payload).await?;
    }
    let now = crate::db::now_unix();
    sqlx::query(
        "INSERT INTO lut_import_failures (proposal_id, reason, created_at)
         SELECT p.id, 'the LUT upload expired before import', ? FROM proposals p
         WHERE p.type = 'lut_look' AND p.status = 'approved' AND p.created_at < ?
           AND NOT EXISTS (SELECT 1 FROM lut_imports i WHERE i.proposal_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM lut_import_failures f WHERE f.proposal_id = p.id)
         ON CONFLICT (proposal_id) DO NOTHING",
    )
    .bind(now)
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO lut_import_failures (proposal_id, reason, created_at)
         SELECT json_extract(payload, '$.proposal_id'),
                'the import job failed before producing a version', ?
         FROM jobs WHERE kind = 'lut_import' AND status = 'failed' AND created_at < ?
           AND json_extract(payload, '$.proposal_id') IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM lut_import_failures f
                           WHERE f.proposal_id = json_extract(payload, '$.proposal_id'))
         ON CONFLICT (proposal_id) DO NOTHING",
    )
    .bind(now)
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    let targets = "SELECT sha256 FROM lut_uploads WHERE proposal_id IN (
            SELECT id FROM proposals WHERE type = 'lut_look' AND status = 'rejected'
            UNION
            SELECT proposal_id FROM lut_import_failures WHERE created_at < ?
            UNION
            SELECT json_extract(payload, '$.proposal_id') FROM jobs
              WHERE kind = 'lut_import' AND status = 'failed' AND created_at < ?
            UNION
            SELECT id FROM proposals p
              WHERE p.type = 'lut_look' AND p.status = 'approved' AND p.created_at < ?
                AND NOT EXISTS (SELECT 1 FROM lut_imports i WHERE i.proposal_id = p.id)
        )";
    let rows: Vec<Vec<u8>> = sqlx::query_scalar(targets)
        .bind(cutoff)
        .bind(cutoff)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?;
    for row in &rows {
        sqlx::query(
            "INSERT INTO lut_blob_deletions (hash, queued_at) VALUES (?, ?)
             ON CONFLICT (hash) DO NOTHING",
        )
        .bind(row.as_slice())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    let delete = "DELETE FROM lut_uploads WHERE proposal_id IN (
            SELECT id FROM proposals WHERE type = 'lut_look' AND status = 'rejected'
            UNION
            SELECT proposal_id FROM lut_import_failures WHERE created_at < ?
            UNION
            SELECT json_extract(payload, '$.proposal_id') FROM jobs
              WHERE kind = 'lut_import' AND status = 'failed' AND created_at < ?
            UNION
            SELECT id FROM proposals p
              WHERE p.type = 'lut_look' AND p.status = 'approved' AND p.created_at < ?
                AND NOT EXISTS (SELECT 1 FROM lut_imports i WHERE i.proposal_id = p.id)
        )";
    sqlx::query(delete)
        .bind(cutoff)
        .bind(cutoff)
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// # Errors
/// A pending publication that cannot be reproduced, or a filesystem failure.
pub(crate) async fn publish_pending(state: &AppState) -> Result<(), ProposalError> {
    let _guard = lock_snapshot(state).await?;
    Ok(())
}

async fn publish_pending_locked(state: &AppState) -> Result<(), ProposalError> {
    loop {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT id, type FROM proposals WHERE publication = 'pending'
             ORDER BY published_version, created_at LIMIT 1",
        )
        .fetch_optional(&state.db)
        .await?;
        let Some((id, kind)) = row else {
            return Ok(());
        };
        let proposal = ProposalId::try_from(id).map_err(|_| ProposalError::Corrupt)?;
        let kind = kind
            .parse::<ProposalKind>()
            .map_err(|_| ProposalError::Corrupt)?;
        let row: PublicationRow = sqlx::query_as(
            "SELECT type, payload, corrected_payload, evidence, published_version, published_hash,
                    status, credential_id, e.synthetic_epoch
             FROM proposals LEFT JOIN experimental_proposals e ON e.proposal_id = proposals.id WHERE id = ?",
        )
        .bind(proposal.as_str())
        .fetch_one(&state.db)
        .await?;
        let version = CommunitySnapshotVersion::new(
            u64::try_from(row.published_version).map_err(|_| ProposalError::Corrupt)?,
        );
        let hash = Sha256Hex::parse(&row.published_hash).map_err(|_| ProposalError::Corrupt)?;
        let active = crate::store::active_snapshot_identity(&state.db).await?;
        let prepared = match recover_prepared(state, version, hash, active.as_ref())? {
            Some(prepared) => prepared,
            None => {
                let status = ProposalStatus::parse(&row.status).ok_or(ProposalError::Corrupt)?;
                let automatic = automatic_registration(&state.db, &proposal).await?;
                let payload = row.corrected_payload.as_deref().unwrap_or(&row.payload);
                let validated =
                    validate_proposal(kind, &row.payload).map_err(|_| ProposalError::Corrupt)?;
                let edit = match (
                    row.synthetic_epoch,
                    status,
                    row.corrected_payload.as_deref(),
                ) {
                    (Some(synthetic_epoch), ProposalStatus::Rejected, correction)
                    | (Some(synthetic_epoch), ProposalStatus::Approved, correction @ Some(_)) => {
                        SnapshotEdit::ReviewSettings {
                            scope: SettingsScope::of(&validated).ok_or(ProposalError::Corrupt)?,
                            synthetic_epoch,
                            correction,
                        }
                    }
                    (Some(_), ProposalStatus::Approved, None) => SnapshotEdit::Unchanged,
                    _ => SnapshotEdit::pending(kind, payload, status, automatic.as_ref()),
                };
                let donations = if status == ProposalStatus::Approved {
                    let evidence: Vec<Evidence> =
                        serde_json::from_str(&row.evidence).map_err(|_| ProposalError::Corrupt)?;
                    evidence_donations(&evidence)
                } else {
                    Vec::new()
                };
                let prepared = prepare_snapshot(state, edit, &donations).await?;
                if prepared.version != version.get()
                    || Sha256Hex::parse(&prepared.content_hash)
                        .map_err(|_| ProposalError::Corrupt)?
                        != hash
                {
                    return Err(ProposalError::Snapshot(
                        "a pending publication cannot be reproduced".to_owned(),
                    ));
                }
                prepared
            }
        };
        publish_prepared(state, &proposal, &prepared).await?;
    }
}

fn recover_prepared(
    state: &AppState,
    version: CommunitySnapshotVersion,
    hash: Sha256Hex,
    active: Option<&(u64, String)>,
) -> Result<Option<PreparedSnapshot>, ProposalError> {
    let target = state.config.snapshot_dir.join(version.to_string());
    if !target.is_dir() {
        return Ok(None);
    }
    let (found, documents) = previous_snapshot(&state.config.snapshot_dir)?;
    if found != version.get() {
        return Ok(None);
    }
    let files: Vec<(String, Vec<u8>)> = documents.into_iter().collect();
    let computed_hash = content_hash(&files);
    if Sha256Hex::parse(&computed_hash).map_err(|_| ProposalError::Corrupt)? != hash {
        return Ok(None);
    }
    let input = active.filter(|(active, _)| *active < found);
    Ok(Some(PreparedSnapshot {
        version: found,
        content_hash: computed_hash,
        input_version: input.map(|(version, _)| *version),
        input_hash: input.map(|(_, hash)| hash.clone()),
        files: files.len(),
        staging: target.clone(),
        target,
    }))
}

#[derive(sqlx::FromRow)]
struct PublicationRow {
    #[sqlx(rename = "type")]
    kind: String,
    payload: String,
    corrected_payload: Option<String>,
    evidence: String,
    published_version: i64,
    published_hash: String,
    status: String,
    credential_id: Option<String>,
    synthetic_epoch: Option<bool>,
}

async fn publish_prepared(
    state: &AppState,
    proposal: &ProposalId,
    prepared: &PreparedSnapshot,
) -> Result<(), ProposalError> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let row: PublicationRow = sqlx::query_as(
        "SELECT type, payload, corrected_payload, evidence, published_version, published_hash,
                status, credential_id, e.synthetic_epoch
         FROM proposals LEFT JOIN experimental_proposals e ON e.proposal_id = proposals.id WHERE id = ?",
    )
    .bind(proposal.as_str())
    .fetch_one(&mut *tx)
    .await?;
    let kind = row
        .kind
        .parse::<ProposalKind>()
        .map_err(|_| ProposalError::Corrupt)?;
    let payload = row.corrected_payload.as_deref().unwrap_or(&row.payload);
    let validated = validate_proposal(kind, payload).map_err(|_| ProposalError::Corrupt)?;
    let scope = SettingsScope::of(&validated);
    let original = row
        .corrected_payload
        .as_ref()
        .map(|_| validate_proposal(kind, &row.payload).map_err(|_| ProposalError::Corrupt))
        .transpose()?;
    let original_scope = original.as_ref().and_then(SettingsScope::of).or(scope);
    let affected_body = match &validated {
        ValidatedPayload::Body(body) => Some(&body.id),
        ValidatedPayload::SchemaChange(schema) => Some(&schema.body),
        ValidatedPayload::Mapping(mapping) => Some(&mapping.body),
        ValidatedPayload::InterfaceProfile(_) => None,
        ValidatedPayload::EpochRange(range) => Some(&range.body),
        _ => return Err(ProposalError::Corrupt),
    };
    let status = ProposalStatus::parse(&row.status).ok_or(ProposalError::Corrupt)?;
    let current: Option<(i64, String)> = sqlx::query_as(
        "SELECT version, content_hash FROM community_snapshot_activation WHERE id = 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let experimental = row.synthetic_epoch.is_some();
    if experimental && status.is_open() {
        let scope = scope.ok_or(ProposalError::Corrupt)?;
        let previous = current.as_ref().map_or(Ok(0), |(version, _)| {
            u64::try_from(*version).map_err(|_| ProposalError::Corrupt)
        })?;
        let is_gap = {
            let bodies = state.bodies.read().await;
            if let Ok(records) = bodies.at(CommunitySnapshotVersion::new(previous)) {
                scope.is_gap(
                    records
                        .get(scope.body.as_str())
                        .map(|record| &record.schema),
                )
            } else {
                let prior = Bodies::load_target(
                    &state.config.bodies_dir,
                    &state.config.snapshot_dir,
                    previous,
                )
                .map_err(|error| ProposalError::Storage(error.to_string()))?;
                scope.is_gap(prior.get(scope.body).map(|record| &record.schema))
            }
        };
        let credential = row.credential_id.as_deref().ok_or(ProposalError::Corrupt)?;
        let id =
            CredentialId::try_from(credential.to_owned()).map_err(|_| ProposalError::Corrupt)?;
        if prepared.input_version.unwrap_or(0) != previous
            || !is_gap
            || !validated.has_experimental_labels()
            || !scope.outside_calibration(&mut tx).await?
            || crate::store::intake_blocked_conn(&mut tx, &id).await?
        {
            sqlx::query("DELETE FROM experimental_proposals WHERE proposal_id = ?")
                .bind(proposal.as_str())
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE proposals SET publication = NULL, published_version = NULL, published_hash = NULL WHERE id = ?")
                .bind(proposal.as_str()).execute(&mut *tx).await?;
            if prepared.staging != prepared.target || prepared.version > previous {
                std::fs::remove_dir_all(&prepared.staging)
                    .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
            }
            tx.commit().await?;
            return Ok(());
        }
        admin::audit_proposal_decision(
            &mut tx,
            &admin::actor_text(Actor::Credential(admin::trust_id(&id)?))?,
            proposal,
            ModDecision::Approve,
            "Applied experimentally before moderation",
        )
        .await?;
        sqlx::query("UPDATE experimental_proposals SET active = 1 WHERE proposal_id = ?")
            .bind(proposal.as_str())
            .execute(&mut *tx)
            .await?;
    }
    let rejection =
        (kind == ProposalKind::Body && status == ProposalStatus::Rejected).then_some(proposal);
    if prepared.staging != prepared.target {
        std::fs::rename(&prepared.staging, &prepared.target)
            .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    }
    if let Err(error) = Bodies::load_target(
        &state.config.bodies_dir,
        &state.config.snapshot_dir,
        prepared.version,
    ) {
        if matches!(
            &error,
            BodiesError::Version { version, .. } if *version == prepared.version
        ) {
            let _ = std::fs::remove_dir_all(&prepared.target);
        }
        return Err(ProposalError::Storage(error.to_string()));
    }
    let proposed = match Bodies::load_active(
        &state.config.bodies_dir,
        &state.config.snapshot_dir,
        Some(prepared.version),
    ) {
        Ok(bodies) => bodies,
        Err(error) => return Err(ProposalError::Storage(error.to_string())),
    };
    let review = experimental && !status.is_open();
    let review_unchanged =
        review && status == ProposalStatus::Approved && row.corrected_payload.is_none();
    let mut repair = None;
    if let Some(scope) = original_scope.filter(|_| !status.is_open() && !review_unchanged) {
        let overlaps: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM experimental_proposals
             WHERE body = ? AND (?2 IS NULL OR (epoch = ?2 AND sim_key = ?3)))",
        )
        .bind(scope.body.as_str())
        .bind(scope.mapping.map(|mapping| i64::from(mapping.epoch)))
        .bind(scope.mapping.map(|mapping| mapping.sim_key.as_str()))
        .fetch_one(&mut *tx)
        .await?;
        repair = overlaps.then_some(scope);
    }
    let authoritative = activate_snapshot(
        &mut tx,
        prepared,
        &proposed,
        current,
        affected_body,
        rejection,
        repair,
    )
    .await?;
    let (mut tx, proposed) = if original_scope.is_some() {
        (tx, Some(proposed))
    } else {
        tx.commit().await?;
        refresh_bodies(state, proposed, authoritative).await;
        (state.db.begin_with("BEGIN IMMEDIATE").await?, None)
    };
    if let Some(scope) = original_scope.filter(|_| !status.is_open()) {
        if review_unchanged {
            sqlx::query("DELETE FROM experimental_proposals WHERE proposal_id = ?")
                .bind(proposal.as_str())
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("DELETE FROM experimental_proposals WHERE body = ? AND (?2 IS NULL OR (epoch = ?2 AND sim_key = ?3))")
                .bind(scope.body.as_str())
                .bind(scope.mapping.map(|mapping| i64::from(mapping.epoch)))
                .bind(scope.mapping.map(|mapping| mapping.sim_key.as_str()))
                .execute(&mut *tx).await?;
        }
    } else if let Some(body) = affected_body.filter(|_| rejection.is_some()) {
        sqlx::query("DELETE FROM experimental_proposals WHERE body = ?")
            .bind(body.as_str())
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE proposals SET publication = 'published' WHERE id = ?")
        .bind(proposal.as_str())
        .execute(&mut *tx)
        .await?;
    if kind == ProposalKind::Body
        && rejection.is_none()
        && let Some(body) = affected_body
    {
        let first: Option<String> = sqlx::query_scalar(
            "SELECT c.id FROM body_first_uploads f JOIN contributions c ON c.id = f.contribution_id
             WHERE f.body = ? AND c.schema_snapshot_version = ?
               AND c.status = 'pending' AND c.render_class = 'colour'",
        )
        .bind(body.as_str())
        .bind(i64::try_from(prepared.version).map_err(|_| ProposalError::Corrupt)?)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = first {
            let id = ContributionId::try_from(id).map_err(|_| ProposalError::Corrupt)?;
            crate::store::enqueue_consistency_score(&mut tx, &id).await?;
        }
    }
    crate::store::request_publication(&mut tx).await?;
    tx.commit().await?;
    if let Some(proposed) = proposed {
        refresh_bodies(state, proposed, authoritative).await;
    }
    Ok(())
}

async fn refresh_bodies(state: &AppState, proposed: Bodies, authoritative: u64) {
    if authoritative == proposed.current_version().get() {
        *state.bodies.write().await = proposed;
    } else if let Ok(bodies) = Bodies::load_active(
        &state.config.bodies_dir,
        &state.config.snapshot_dir,
        Some(authoritative),
    ) {
        *state.bodies.write().await = bodies;
    }
}

async fn activate_snapshot(
    tx: &mut SqliteConnection,
    prepared: &PreparedSnapshot,
    proposed: &Bodies,
    current: Option<(i64, String)>,
    affected_body: Option<&looklab_schema::BodyId>,
    rejection: Option<&ProposalId>,
    repair: Option<SettingsScope<'_>>,
) -> Result<u64, ProposalError> {
    let previous = current.as_ref().map_or(Ok(0), |(version, _)| {
        u64::try_from(*version).map_err(|_| ProposalError::Corrupt)
    })?;
    let version = i64::try_from(prepared.version).map_err(|_| ProposalError::Corrupt)?;
    let (activate, authoritative) = match current {
        None => (true, version),
        Some((active, _)) if active > version => (false, active),
        Some((active, hash)) if active == version => {
            if hash != prepared.content_hash {
                return Err(ProposalError::Corrupt);
            }
            (false, active)
        }
        Some(_) => (true, version),
    };
    if activate {
        sqlx::query(
            "INSERT INTO community_snapshot_activation
             (id, version, content_hash, input_version, input_hash, activated_at)
             VALUES (1, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
               version = excluded.version,
               content_hash = excluded.content_hash,
               input_version = excluded.input_version,
               input_hash = excluded.input_hash,
               activated_at = excluded.activated_at",
        )
        .bind(version)
        .bind(&prepared.content_hash)
        .bind(
            prepared
                .input_version
                .and_then(|value| i64::try_from(value).ok()),
        )
        .bind(&prepared.input_hash)
        .bind(now_unix())
        .execute(&mut *tx)
        .await?;
        if let Some(body) = affected_body {
            if let Some(proposal) = rejection {
                reject_body_evidence(tx, body, proposal, None).await?;
            }
            let previous_schema = proposed
                .at(CommunitySnapshotVersion::new(previous))
                .ok()
                .and_then(|records| records.get(body.as_str()))
                .map(|record| &record.schema);
            let new_schema = proposed.get(body).map(|record| &record.schema);
            if rejection.is_some()
                || previous_schema.map(|schema| &schema.epochs)
                    != new_schema.map(|schema| &schema.epochs)
            {
                if let Some(repair) = repair {
                    crate::intake::reinterpret_in(
                        tx,
                        proposed,
                        body,
                        previous_schema,
                        repair.mapping,
                        now_unix(),
                    )
                    .await?;
                }
                let now = now_unix();
                crate::model_events::rebind_photo_fit_scopes(tx, body, new_schema, now).await?;
                crate::model_events::schema_reinterpreted(tx, body, now).await?;
            }
            if rejection.is_none() && repair.is_none() {
                crate::intake::resolve_waiting_in(tx, proposed, Some(body), now_unix()).await?;
            }
        }
    }
    u64::try_from(authoritative).map_err(|_| ProposalError::Corrupt)
}

pub(crate) async fn reject_body_evidence(
    tx: &mut SqliteConnection,
    body: &looklab_schema::BodyId,
    proposal: &ProposalId,
    new_receipt: Option<&ContributionId>,
) -> Result<(), ProposalError> {
    let contributions: Vec<String> = sqlx::query_scalar(
        "INSERT INTO contribution_rejections
         (contribution_id, moderator_credential, reason, rejected_at)
         SELECT c.id, m.moderator_credential, m.reason, m.decided_at
         FROM contributions c CROSS JOIN moderation_decisions m
         WHERE c.body_id = ? AND c.status != 'withdrawn' AND m.proposal_id = ? AND m.decision = ?
           AND (? IS NULL OR c.id = ?)
         ON CONFLICT(contribution_id) DO NOTHING
         RETURNING contribution_id",
    )
    .bind(body.as_str())
    .bind(proposal.as_str())
    .bind(ModDecision::Reject.as_str())
    .bind(new_receipt.map(ContributionId::as_str))
    .bind(new_receipt.map(ContributionId::as_str))
    .fetch_all(&mut *tx)
    .await?;
    for id in contributions {
        let id = crate::ids::ContributionId::try_from(id).map_err(|_| ProposalError::Corrupt)?;
        sqlx::query("UPDATE contributions SET status = 'quarantined' WHERE id = ?")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE contribution_images
             SET status = 'quarantined', status_reason =
                 (SELECT reason FROM contribution_rejections WHERE contribution_id = ?)
             WHERE contribution_id = ? AND status != 'quarantined'",
        )
        .bind(id.as_str())
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        if new_receipt.is_none() {
            crate::model_events::contribution_rejected(tx, &id, now_unix()).await?;
        }
    }
    Ok(())
}

async fn prepare_snapshot(
    state: &AppState,
    edit: SnapshotEdit<'_>,
    extra: &[FixtureDonation],
) -> Result<PreparedSnapshot, ProposalError> {
    let dir = &state.config.snapshot_dir;
    let (previous_version, mut documents) = previous_snapshot(dir)?;
    let shipped = baseline_documents(state)?;
    if previous_version == 0 && documents.is_empty() {
        documents = shipped;
    } else {
        // A shipped body entity is a registration; a snapshot document wins a shared path.
        for (path, bytes) in shipped {
            if path.starts_with("bodies/") && path.ends_with(".body.yaml") {
                documents.entry(path).or_insert(bytes);
            }
        }
    }
    let input_hash = content_hash(
        &documents
            .iter()
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect::<Vec<_>>(),
    );
    let mut removals = None;
    let changes = match edit {
        SnapshotEdit::Proposal { kind, payload } => {
            let validated = validate_proposal(kind, payload)
                .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
            if let ValidatedPayload::Body(body) = &validated
                && !mapping_status_supported(body, extra)
            {
                return Err(ProposalError::InvalidPayload(
                    "mapping_status: a fixture-backed body needs a fixture donation for it"
                        .to_owned(),
                ));
            }
            if let ValidatedPayload::SchemaChange(schema) = &validated
                && !documents.contains_key(&export_name(body_export_path(&schema.body))?)
            {
                return Err(ProposalError::InvalidPayload(
                    "schema_change: the body entity must be registered first".to_owned(),
                ));
            }
            documents_for(state, &validated, payload, &documents)?
        }
        SnapshotEdit::Register { body, schema } => {
            let body_id = looklab_schema::validate_body(body)
                .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?
                .id;
            let entity = export_name(body_export_path(&body_id))?;
            let control = export_name(schema_export_path(&body_id))?;
            if documents.contains_key(&control) {
                return Err(ProposalError::InvalidPayload(format!(
                    "{body_id} already has a control schema"
                )));
            }
            let mut changes = vec![(control, schema.as_bytes().to_vec())];
            if !documents.contains_key(&entity) {
                changes.push((entity, body.as_bytes().to_vec()));
            }
            changes
        }
        SnapshotEdit::Reject(body) => {
            removals = Some([
                export_name(body_export_path(body))?,
                export_name(schema_export_path(body))?,
            ]);
            Vec::new()
        }
        SnapshotEdit::SplitProvisional {
            body,
            epoch,
            versions,
        } => {
            let (path, schema) = base_schema_document(state, &documents, body)?;
            let updated = looklab_schema::split_provisional_versions(&schema, epoch, versions)
                .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
            vec![(path, updated.into_bytes())]
        }
        SnapshotEdit::ReviewSettings {
            scope,
            synthetic_epoch,
            correction,
        } => {
            let path = export_name(schema_export_path(scope.body))?;
            match scope.mapping {
                Some(mapping) => {
                    let schema = documents.get(&path).ok_or(ProposalError::Corrupt)?;
                    let schema = looklab_schema::validate_control_schema(
                        std::str::from_utf8(schema).map_err(|_| ProposalError::Corrupt)?,
                    )
                    .map_err(|_| ProposalError::Corrupt)?;
                    let updated = looklab_schema::remove_sim_mapping(
                        &schema,
                        mapping.epoch,
                        &mapping.sim_key,
                        synthetic_epoch,
                    )
                    .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
                    let updated = if let Some(correction) = correction {
                        let replacement = validate_proposal(ProposalKind::Mapping, correction)
                            .map_err(|errors| {
                                ProposalError::InvalidPayload(join_errors(&errors))
                            })?;
                        let replacement =
                            SettingsScope::of(&replacement).ok_or(ProposalError::Corrupt)?;
                        let remaining = looklab_schema::validate_control_schema(&updated).map_err(
                            |errors| ProposalError::InvalidPayload(join_errors(&errors)),
                        )?;
                        if !replacement.is_gap(Some(&remaining)) {
                            return Err(ProposalError::InvalidPayload("the correction must fit the firmware range and not overlap another mapping".to_owned()));
                        }
                        let mapping = replacement.mapping.ok_or(ProposalError::Corrupt)?;
                        apply_sim_mapping(
                            &updated,
                            mapping.epoch,
                            &mapping.firmware_from,
                            mapping.firmware_to.as_ref(),
                            &mapping.native_sim(),
                        )
                        .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?
                    } else {
                        updated
                    };
                    vec![(path, updated.into_bytes())]
                }
                None => {
                    if let Some(correction) = correction {
                        vec![(path, correction.as_bytes().to_vec())]
                    } else {
                        documents.remove(&path);
                        Vec::new()
                    }
                }
            }
        }
        SnapshotEdit::Unchanged => Vec::new(),
    };
    let input_version = Some(previous_version);
    for path in removals.into_iter().flatten() {
        documents.remove(&path);
    }
    for (path, bytes) in changes {
        documents.insert(path, bytes);
    }
    let mut donations = approved_donations(&state.db).await?;
    donations.extend(extra.iter().cloned());
    dedupe_donations(&mut donations);
    let mut attachments: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut published = Vec::with_capacity(donations.len());
    for donation in &donations {
        let entry = published_donation(donation);
        published.push(entry.clone());
        let Some(source) = &donation.source else {
            continue;
        };
        donation.validate().map_err(|errors| {
            ProposalError::Snapshot(format!(
                "a donated fixture is not publishable: {}",
                join_errors(&errors)
            ))
        })?;
        if source != &looklab_schema::fixture_source(donation.sha256) {
            return Err(ProposalError::Snapshot(
                "a donated fixture source does not name its digest".to_owned(),
            ));
        }
        let bytes = state
            .blobs
            .get(BlobHash::from_bytes(*donation.sha256.as_bytes()))
            .map_err(|_| ProposalError::Snapshot("a donated fixture is unreadable".to_owned()))?
            .ok_or_else(|| {
                ProposalError::Snapshot(format!("the fixture {} is missing", donation.file))
            })?;
        if bytes.len() as u64 != donation.size {
            return Err(ProposalError::Snapshot(format!(
                "the fixture {} does not match its recorded size",
                donation.file
            )));
        }
        let file = FixtureFileName::parse(&donation.file).map_err(|_| {
            ProposalError::Snapshot(format!(
                "the fixture {} is not a plain file name",
                donation.file
            ))
        })?;
        let Some(path) = entry.placement.snapshot_path(file) else {
            return Err(ProposalError::Snapshot(format!(
                "the fixture {} has no published placement",
                donation.file
            )));
        };
        match attachments.get(&path) {
            Some(existing) if existing != &bytes => {
                return Err(ProposalError::Snapshot(format!(
                    "two donations share the file name {}",
                    donation.file
                )));
            }
            Some(_) => {}
            None => {
                attachments.insert(path, bytes);
            }
        }
    }
    documents.insert(
        FIXTURE_MANIFEST.to_owned(),
        fixture_manifest_toml(&published).into_bytes(),
    );
    let version = previous_version + 1;
    let staging = dir.join(format!("v{version}.tmp"));
    let target = dir.join(format!("v{version}"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    }
    let files: Vec<(String, Vec<u8>)> = documents
        .iter()
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    let manifest = SnapshotManifest {
        version,
        content_hash: content_hash(&files),
    };
    let manifest_json = serde_json::to_string(&manifest).map_err(|_| ProposalError::Corrupt)?;
    std::fs::create_dir_all(&staging)
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    for (relative, bytes) in documents.iter().chain(attachments.iter()) {
        let file = staging.join(relative);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
        }
        std::fs::write(&file, bytes).map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    }
    std::fs::write(staging.join(SNAPSHOT_MANIFEST), manifest_json)
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    let failures = looklab_schema::validate_snapshot_dir(&staging)
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    if !failures.is_empty() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ProposalError::Snapshot(format!(
            "the approved documents do not validate: {failures:?}"
        )));
    }
    Ok(PreparedSnapshot {
        version,
        content_hash: manifest.content_hash,
        input_version,
        input_hash: Some(input_hash),
        files: files.len() + attachments.len(),
        staging,
        target,
    })
}

fn baseline_documents(state: &AppState) -> Result<BTreeMap<String, Vec<u8>>, ProposalError> {
    let root = state
        .config
        .bodies_dir
        .parent()
        .ok_or_else(|| ProposalError::Snapshot("bodies directory has no parent".to_owned()))?;
    let mut shipped = BTreeMap::new();
    for sub in ["bodies", "interfaces"] {
        collect_documents(&root.join(sub), sub, &mut shipped)?;
    }
    let mut documents = BTreeMap::new();
    for (path, bytes) in shipped {
        let text = std::str::from_utf8(&bytes).map_err(|_| ProposalError::Corrupt)?;
        let export = if path.starts_with("bodies/") && path.ends_with(".body.yaml") {
            let body = looklab_schema::validate_body(text).map_err(|errors| {
                ProposalError::Snapshot(format!(
                    "the shipped body {path} is invalid: {}",
                    join_errors(&errors)
                ))
            })?;
            body_export_path(&body.id)
        } else if path.starts_with("bodies/") {
            let schema = looklab_schema::validate_control_schema(text).map_err(|errors| {
                ProposalError::Snapshot(format!(
                    "the shipped schema {path} is invalid: {}",
                    join_errors(&errors)
                ))
            })?;
            schema_export_path(&schema.body)
        } else {
            let profile = looklab_schema::validate_interface_profile(text).map_err(|errors| {
                ProposalError::Snapshot(format!(
                    "the shipped interface {path} is invalid: {}",
                    join_errors(&errors)
                ))
            })?;
            interface_export_path(&profile.id)
        };
        documents.insert(export, bytes);
    }
    Ok(documents)
}

fn dedupe_donations(donations: &mut Vec<FixtureDonation>) {
    let mut seen = std::collections::HashSet::new();
    donations.retain(|donation| seen.insert((donation.file.clone(), donation.sha256.to_string())));
}

fn documents_for(
    state: &AppState,
    validated: &ValidatedPayload,
    payload: &str,
    base: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<(String, Vec<u8>)>, ProposalError> {
    let document = match validated {
        ValidatedPayload::Body(body) => vec![(
            export_name(body_export_path(&body.id))?,
            payload.as_bytes().to_vec(),
        )],
        ValidatedPayload::SchemaChange(schema) => vec![(
            export_name(schema_export_path(&schema.body))?,
            payload.as_bytes().to_vec(),
        )],
        ValidatedPayload::InterfaceProfile(profile) => vec![(
            export_name(interface_export_path(&profile.id))?,
            payload.as_bytes().to_vec(),
        )],
        ValidatedPayload::Mapping(mapping) => {
            let (path, schema) = base_schema_document(state, base, &mapping.body)?;
            let updated = apply_sim_mapping(
                &schema,
                mapping.epoch,
                &mapping.firmware_from,
                mapping.firmware_to.as_ref(),
                &mapping.native_sim(),
            )
            .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
            vec![(path, updated.into_bytes())]
        }
        ValidatedPayload::EpochRange(range) => {
            let (path, schema) = base_schema_document(state, base, &range.body)?;
            let updated = looklab_schema::apply_epoch_range(
                &schema,
                range.epoch,
                &looklab_schema::FirmwareRange {
                    from: range.firmware_from.clone(),
                    to: range.firmware_to.clone(),
                },
            )
            .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
            vec![(path, updated.into_bytes())]
        }
        ValidatedPayload::LutLook(_)
        | ValidatedPayload::EpochSplit(_)
        | ValidatedPayload::LookSplit(_)
        | ValidatedPayload::GateOverride(_) => {
            return Err(ProposalError::Snapshot(
                "this proposal kind has no document".to_owned(),
            ));
        }
    };
    Ok(document)
}

/// A body's control schema document: the snapshot's when it has one, else the shipped file.
fn base_schema_document(
    state: &AppState,
    base: &BTreeMap<String, Vec<u8>>,
    body: &looklab_schema::BodyId,
) -> Result<(String, String), ProposalError> {
    let path = export_name(schema_export_path(body))?;
    let schema = match base.get(&path) {
        Some(bytes) => String::from_utf8(bytes.clone()).map_err(|_| ProposalError::Corrupt)?,
        None => {
            let file = state
                .config
                .bodies_dir
                .join(format!("{}.yaml", body.as_str().replace('/', "-")));
            let text = std::fs::read_to_string(&file)
                .map_err(|_| ProposalError::Snapshot(format!("no control schema for {body}")))?;
            let shipped = looklab_schema::validate_control_schema(&text)
                .map_err(|errors| ProposalError::InvalidPayload(join_errors(&errors)))?;
            if shipped.body != *body {
                return Err(ProposalError::Snapshot(format!(
                    "{} belongs to another body",
                    file.display()
                )));
            }
            text
        }
    };
    Ok((path, schema))
}

fn export_name(path: String) -> Result<String, ProposalError> {
    let name = path.rsplit('/').next().unwrap_or(&path);
    if name.len() > MAX_EXPORT_NAME_BYTES {
        return Err(ProposalError::Snapshot(
            "the export file name is too long".to_owned(),
        ));
    }
    Ok(path)
}

fn previous_snapshot(dir: &Path) -> Result<(u64, BTreeMap<String, Vec<u8>>), ProposalError> {
    let mut best: Option<(u64, PathBuf)> = None;
    if dir.is_dir() {
        let entries =
            std::fs::read_dir(dir).map_err(|error| ProposalError::Snapshot(error.to_string()))?;
        for entry in entries {
            let entry = entry.map_err(|error| ProposalError::Snapshot(error.to_string()))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(version) = name
                .strip_prefix('v')
                .and_then(|digits| digits.parse().ok())
            else {
                continue;
            };
            if best.as_ref().is_none_or(|(current, _)| version > *current) {
                best = Some((version, path));
            }
        }
    }
    let Some((version, path)) = best else {
        return Ok((0, BTreeMap::new()));
    };
    let manifest_bytes = std::fs::metadata(path.join(SNAPSHOT_MANIFEST))
        .map(|metadata| metadata.len())
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    if manifest_bytes > SNAPSHOT_MANIFEST_MAX_BYTES {
        return Err(ProposalError::Snapshot(
            "snapshot manifest too large".to_owned(),
        ));
    }
    let manifest: SnapshotManifest = serde_json::from_str(
        &std::fs::read_to_string(path.join(SNAPSHOT_MANIFEST))
            .map_err(|error| ProposalError::Snapshot(error.to_string()))?,
    )
    .map_err(|_| ProposalError::Snapshot("unreadable snapshot manifest".to_owned()))?;
    let mut documents = BTreeMap::new();
    for sub in ["bodies", "interfaces"] {
        collect_documents(&path.join(sub), sub, &mut documents)?;
    }
    if let Ok(bytes) = std::fs::read(path.join(FIXTURE_MANIFEST)) {
        documents.insert(FIXTURE_MANIFEST.to_owned(), bytes);
    }
    let files: Vec<(String, Vec<u8>)> = documents
        .iter()
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    if content_hash(&files) != manifest.content_hash {
        return Err(ProposalError::Snapshot(
            "the previous snapshot does not match its content hash".to_owned(),
        ));
    }
    let failures = looklab_schema::validate_snapshot_dir(&path)
        .map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    if !failures.is_empty() {
        return Err(ProposalError::Snapshot(format!(
            "the previous snapshot does not validate: {failures:?}"
        )));
    }
    Ok((version, documents))
}

fn collect_documents(
    dir: &Path,
    prefix: &str,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), ProposalError> {
    if !dir.is_dir() {
        return Ok(());
    }
    let entries =
        std::fs::read_dir(dir).map_err(|error| ProposalError::Snapshot(error.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|error| ProposalError::Snapshot(error.to_string()))?;
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| ProposalError::Snapshot("non-UTF-8 path".to_owned()))?;
            collect_documents(&path, &format!("{prefix}/{name}"), out)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "yaml")
        {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| ProposalError::Snapshot("non-UTF-8 path".to_owned()))?;
            let bytes =
                std::fs::read(&path).map_err(|error| ProposalError::Snapshot(error.to_string()))?;
            out.insert(format!("{prefix}/{name}"), bytes);
        }
    }
    Ok(())
}

pub(crate) fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        (time % 3600) / 60,
        time % 60
    )
}

/// Howard Hinnant's `civil_from_days`, for the audit-free timestamp format.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_matches_a_known_instant() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn a_round_trip_report_has_one_entry_per_bake_cct() {
        let payload = include_str!("../../../data/interfaces/example-app-lut3d-v1.yaml");
        let report = round_trip_report(payload).expect("report");
        assert_eq!(report.ccts[0].cct, 6500.0);
        assert!(!report.ccts.is_empty());
        assert!(report.probes > 0);
    }
}
