// SPDX-License-Identifier: AGPL-3.0-or-later
//! Camera bundle assembly (docs/03 §5, docs/04 §2).
//!
//! Bundles publish independently of Look versions. A revision pins every
//! selected realization's family target, parameters and artifact hashes.

use looklab_publish::{ArtifactBlob, ArtifactName};
use looklab_schema::{
    ArtifactBinding, ArtifactRole, BodyId, BodyRealizationId, BodyStateVersion, BundleExclusion,
    BundleExclusionReason, BundleSimEntry, ControlEpochId, LookId, MatchBundleRevision,
    ModelVersionId, ProjectionUse, PublishedTargetId, QualificationCapability,
    RealizationRevisionId, SelectionScope, Sha256Hex, SimKey, SourceRef, TargetEligibilityStatus,
};
use looklab_server::model_store::{self, StoredRealizationRevision};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::body::DataDir;
use crate::config::WorkerConfig;
use crate::db;
use crate::error::{Result, WorkerError};
use crate::jobs::JobOwnership;

/// A revision plus its artifact bytes, ready for the bundle registry.
struct AssembledBundle {
    specs: Vec<(MatchBundleRevision, SelectionScope)>,
    blobs: Vec<ArtifactBlob>,
}

impl AssembledBundle {
    fn artifact_bindings(&self, manifest: &MatchBundleRevision) -> Vec<ArtifactBinding> {
        let mut bindings = Vec::new();
        for blob in &self.blobs {
            let role = match blob.name.as_str() {
                "body.yaml" => Some(ArtifactRole::Manifest),
                "transform.yaml" => Some(ArtifactRole::InputTransform),
                "profile.yaml" => Some(ArtifactRole::CalibrationProfile),
                "body_params.json" => Some(ArtifactRole::BodyRealizationParams),
                "gauge.json" => Some(ArtifactRole::Gauge),
                _ => None,
            };
            if let Some(role) = role {
                bindings.push(ArtifactBinding {
                    sha256: Sha256Hex::from_bytes(Sha256::digest(&blob.bytes).into()),
                    role,
                });
            }
        }
        for sim in &manifest.sims {
            bindings.push(ArtifactBinding {
                sha256: sim.base_artifact,
                role: ArtifactRole::Look,
            });
            bindings.push(ArtifactBinding {
                sha256: sim.control_response,
                role: ArtifactRole::ControlResponse,
            });
            if let Some(covariance) = sim.covariance {
                bindings.push(ArtifactBinding {
                    sha256: covariance,
                    role: ArtifactRole::Covariance,
                });
            }
            if let Some(params) = sim.realization_params {
                bindings.push(ArtifactBinding {
                    sha256: params,
                    role: ArtifactRole::RealizationParams,
                });
            }
        }
        bindings
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_epoch(
    pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
    body: &BodyId,
    epoch: u32,
    body_state_version: BodyStateVersion,
) -> Result<()> {
    let mut tx = model_store::begin_immediate(pool).await?;
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM publication WHERE id = 1")
        .fetch_one(&mut *tx)
        .await?;
    let records = record_epoch_revisions(
        &mut tx,
        config,
        snapshot_version,
        snapshot_root,
        body,
        epoch,
        body_state_version,
    )
    .await?;
    if records.is_empty() {
        return Ok(());
    }
    let sources = crate::source_identity::sources().storage();
    let job = ownership.server_id();
    let now = crate::clock::now_unix();
    let current = model_store::current_bundles(&mut tx).await?;
    for (id, scope) in records {
        let use_ = match scope {
            SelectionScope::Qualified => ProjectionUse::QualifiedMatch,
            SelectionScope::Experimental => ProjectionUse::ExperimentalMatch,
            SelectionScope::Unassessed => unreachable!("assembled bundles have a selection scope"),
        };
        let expected = current
            .iter()
            .find(|head| head.body == *body && head.epoch == epoch && head.use_ == use_)
            .map(|head| &head.bundle);
        let dependencies =
            model_store::dependencies(&mut tx, "bundle_revision", &id.to_hex()).await?;
        let snapshot = model_store::dependency_snapshot(&mut tx, &dependencies).await?;
        let outcome = model_store::select_bundle(
            &mut tx,
            &model_store::BundleSelection {
                body,
                epoch,
                use_,
                id: &id,
                expected,
                lease: model_store::JobLease {
                    job: &job,
                    attempts: ownership.attempts,
                },
                sources: &sources,
                snapshot: &snapshot,
            },
            now,
        )
        .await?;
        if let model_store::BundleSelectionOutcome::Rejected(rejection) = outcome {
            tracing::warn!(%body, epoch, ?rejection, "bundle selection was fenced");
        }
    }
    let changed: bool = sqlx::query_scalar("SELECT generation <> ? FROM publication WHERE id = 1")
        .bind(generation)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    if changed {
        let _ = crate::jobs::request_publish(pool, now).await?;
    }
    Ok(())
}

/// # Errors
/// Propagates assembly, storage or serialization failures.
async fn record_epoch_revisions(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
    body: &BodyId,
    epoch: u32,
    body_state_version: BodyStateVersion,
) -> Result<Vec<(looklab_schema::MatchBundleRevisionId, SelectionScope)>> {
    let Some(assembled) = assemble_epoch(
        conn,
        config,
        snapshot_version,
        snapshot_root,
        body,
        epoch,
        body_state_version,
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    persist_blobs(config, &assembled.blobs)?;
    let mut recorded = Vec::with_capacity(assembled.specs.len());
    for (manifest, scope) in &assembled.specs {
        let id = model_store::insert_bundle_revision(
            conn,
            &model_store::NewBundleRevision {
                body,
                epoch,
                manifest: &manifest.manifest(),
                artifacts: &assembled.artifact_bindings(manifest),
                dependencies: &[],
            },
            crate::clock::now_unix(),
        )
        .await?;
        recorded.push((id, *scope));
    }
    Ok(recorded)
}

#[derive(Default)]
struct BundleDraft {
    sims: Vec<BundleSimEntry>,
    excluded: Vec<BundleExclusion>,
    pins: Option<(u32, u32)>,
}

impl BundleDraft {
    async fn push(
        &mut self,
        config: &WorkerConfig,
        conn: &mut SqliteConnection,
        sim: &SimKey,
        revision: std::result::Result<&StoredRealizationRevision, BundleExclusionReason>,
        body_params: Sha256Hex,
        blobs: &mut Vec<ArtifactBlob>,
    ) -> Result<()> {
        let weights = match revision {
            Ok(revision) => Some(resolve_weights(conn, config, revision).await?),
            Err(_) => None,
        };
        let rendered = revision.and_then(|revision| {
            let pins = (
                revision.input_transform_version,
                revision.body_state_version.get(),
            );
            if self.pins.is_some_and(|existing| existing != pins) {
                return Err(BundleExclusionReason::IncompatibleRevision);
            }
            let mut entry = bundle_sim(config, sim.clone(), revision, body_params, blobs)?;
            entry.weights = weights;
            self.pins.get_or_insert(pins);
            Ok(entry)
        });
        match rendered {
            Ok(entry) => self.sims.push(entry),
            Err(reason) => self.excluded.push(BundleExclusion {
                native_sim: sim.clone(),
                reason,
            }),
        }
        Ok(())
    }
}

/// # Errors
/// Propagates storage, blob or transform failures.
async fn assemble_epoch(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
    body: &BodyId,
    epoch: u32,
    body_state_version: BodyStateVersion,
) -> Result<Option<AssembledBundle>> {
    let resources = DataDir::new(snapshot_root).load(body)?;
    let Some(control_epoch) = resources
        .schema
        .epochs
        .iter()
        .find(|candidate| candidate.id == epoch)
    else {
        return Ok(None);
    };
    if control_epoch.native_sims.is_empty() {
        return Ok(None);
    }
    let Some(state) = model_store::body_state(conn, body, body_state_version).await? else {
        return Ok(None);
    };
    if state.stage != looklab_schema::BodyStateStage::Published {
        return Ok(None);
    }
    let schema_bytes = resources.schema.source().as_bytes().to_vec();
    let mut blobs = vec![ArtifactBlob::new(
        ArtifactName::new("body.yaml")?,
        schema_bytes,
    )];
    read_pin(
        config,
        &state.pins.input_transform,
        "transform.yaml",
        &mut blobs,
    )?;
    if let Some(profile) = &state.pins.profile {
        read_pin(config, profile, "profile.yaml", &mut blobs)?;
    }
    read_pin(
        config,
        &state.pins.body_params,
        "body_params.json",
        &mut blobs,
    )?;
    read_pin(config, &state.pins.gauge, "gauge.json", &mut blobs)?;
    let body_params = state.pins.body_params.sha256;
    let mut qualified = BundleDraft::default();
    let mut experimental = BundleDraft::default();
    for native in &control_epoch.native_sims {
        let family = LookId::new(native.look.as_str())
            .map_err(|error| WorkerError::Data(error.to_string()))?;
        let choice = select(conn, body, epoch, &native.key, &family, body_state_version).await?;
        qualified
            .push(
                config,
                conn,
                &native.key,
                choice
                    .qualified
                    .map(|index| &choice.revisions[index])
                    .ok_or(choice.absence()),
                body_params,
                &mut blobs,
            )
            .await?;
        experimental
            .push(
                config,
                conn,
                &native.key,
                choice
                    .experimental
                    .map(|index| &choice.revisions[index])
                    .ok_or(choice.absence()),
                body_params,
                &mut blobs,
            )
            .await?;
    }
    let same_sims = qualified.sims == experimental.sims;
    let mut specs = Vec::with_capacity(2);
    for (draft, scope) in [
        (qualified, SelectionScope::Qualified),
        (experimental, SelectionScope::Experimental),
    ] {
        let Some((transform, params)) = draft.pins else {
            continue;
        };
        if scope == SelectionScope::Experimental && same_sims {
            continue;
        }
        specs.push((
            MatchBundleRevision {
                id: looklab_schema::MatchBundleRevisionId::from_digest([0; 32]),
                body: body.clone(),
                epoch: ControlEpochId::new(epoch),
                schema_snapshot_version: snapshot_version,
                input_transform_version: transform,
                body_state_version,
                body_realization_params_version: params,
                sims: draft.sims,
                excluded: draft.excluded,
                manifest_hash: looklab_schema::MatchBundleRevisionId::from_digest([0; 32]),
                producer: SourceRef::new(format!("looklab-worker/{}", env!("CARGO_PKG_VERSION")))
                    .map_err(|error| WorkerError::Data(error.to_string()))?,
                created_at: crate::clock::now_unix(),
            }
            .sealed(),
            scope,
        ));
    }
    Ok((!specs.is_empty()).then_some(AssembledBundle { specs, blobs }))
}

fn digest(bytes: &[u8]) -> Result<Sha256Hex> {
    Ok(Sha256Hex::from_bytes(Sha256::digest(bytes).into()))
}

fn persist_blobs(config: &WorkerConfig, blobs: &[ArtifactBlob]) -> Result<()> {
    use looklab_server::{BlobHash, BlobStore as _, FsBlobStore};

    let store =
        FsBlobStore::new(&config.blobs).map_err(|error| WorkerError::Data(error.to_string()))?;
    for blob in blobs {
        let hash = BlobHash::of(&blob.bytes);
        let path = config.blobs.join(hash.to_hex());
        match std::fs::read(&path) {
            Ok(existing) if existing == blob.bytes => continue,
            Ok(_) => {
                return Err(WorkerError::Data(format!(
                    "{}: stored bytes do not match their content address",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                store
                    .put(hash, &blob.bytes)
                    .map_err(|error| WorkerError::Data(error.to_string()))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_pin(
    config: &WorkerConfig,
    binding: &ArtifactBinding,
    name: &str,
    blobs: &mut Vec<ArtifactBlob>,
) -> Result<()> {
    let hash = binding.sha256.to_hex();
    let path = config.blobs.join(&hash);
    let bytes = std::fs::read(&path)
        .map_err(|error| WorkerError::Data(format!("{}: {error}", path.display())))?;
    let actual = digest(&bytes)?.to_hex();
    if actual != hash {
        return Err(WorkerError::Data(format!(
            "{}: bytes hash to {actual}, the body state pins {hash}",
            path.display()
        )));
    }
    blobs.push(ArtifactBlob::new(ArtifactName::new(name)?, bytes));
    Ok(())
}

fn bundle_sim(
    config: &WorkerConfig,
    sim: SimKey,
    revision: &StoredRealizationRevision,
    body_params: Sha256Hex,
    blobs: &mut Vec<ArtifactBlob>,
) -> std::result::Result<BundleSimEntry, BundleExclusionReason> {
    let base = binding(revision, ArtifactRole::Look)
        .ok_or(BundleExclusionReason::NoPublishedRealization)?;
    let crm = binding(revision, ArtifactRole::ControlResponse)
        .ok_or(BundleExclusionReason::NoControlResponse)?;
    let covariance = binding(revision, ArtifactRole::Covariance);
    let realization_params = binding(revision, ArtifactRole::RealizationParams)
        .ok_or(BundleExclusionReason::IncompatibleRevision)?;
    for binding in [Some(base), Some(crm), covariance, Some(realization_params)]
        .into_iter()
        .flatten()
    {
        read(config, binding, blobs)?;
    }
    Ok(BundleSimEntry {
        native_sim: sim,
        realization: revision.id.clone(),
        family_version: revision.target.clone(),
        base_artifact: base.sha256,
        control_response: crm.sha256,
        covariance: covariance.map(|binding| binding.sha256),
        control_response_version: revision.control_response_version,
        clip_k: revision.clip_k,
        realization_params_version: revision.version.get(),
        body_params: Some(body_params),
        realization_params: Some(realization_params.sha256),
        weights: None,
    })
}

async fn resolve_weights(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    revision: &StoredRealizationRevision,
) -> Result<looklab_schema::BundleWeights> {
    use looklab_schema::{
        BundleWeightBasis, BundleWeights, CellId, ModelReportId, WeightCell, WeightEvidence,
    };
    let release_hash = model_store::family_release_hash(conn, &revision.target).await?;
    let mut basis = BundleWeightBasis {
        family_release: release_hash,
        by_encoding: Default::default(),
    };
    if let Some(hash) = release_hash {
        let bytes = std::fs::read(config.blobs.join(hash.to_hex()))
            .map_err(|error| WorkerError::Data(error.to_string()))?;
        if digest(&bytes)? != hash {
            return Err(WorkerError::Data("family release hash mismatch".to_owned()));
        }
        let release: crate::refit::ReleaseRecord = serde_json::from_slice(&bytes)?;
        if release.version != revision.target.version.get() {
            return Err(WorkerError::Data(
                "family release names a different version".to_owned(),
            ));
        }
        if let Some(transfer) = release
            .holdout_measurements
            .and_then(|measurements| measurements.transfer)
        {
            let field = transfer.discrepancy.field;
            let probes = looklab_model::probes::v1();
            for space in looklab_color::RgbSpace::ALL {
                let encoding = crate::model_assessment::artifacts::output_encoding(space);
                for probe in &probes.probes {
                    let input = looklab_model::LookInput::new(probe.xyz);
                    if field.evidence_at(&input, space) {
                        let cell =
                            CellId::new(format!("cell-{}", looklab_fit::model_error::cell(&input)))
                                .map_err(|error| WorkerError::Data(error.to_string()))?;
                        basis.by_encoding.entry(encoding).or_default().insert(
                            cell,
                            WeightCell {
                                evidence: WeightEvidence::FamilyTransfer,
                                moment: field.at(&input, space),
                            },
                        );
                    }
                }
            }
        }
    }
    let reports: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM model_reports WHERE candidate_id = ? AND capability = ?
         ORDER BY created_at DESC, rowid DESC",
    )
    .bind(revision.id.to_string())
    .bind(QualificationCapability::NativePrediction.as_str())
    .fetch_all(&mut *conn)
    .await?;
    for id in reports {
        let id = ModelReportId::parse(&id).map_err(|error| WorkerError::Data(error.to_string()))?;
        if !model_store::report_current(conn, &id).await? {
            continue;
        }
        let Some(stored) = model_store::report(conn, &id).await? else {
            continue;
        };
        basis.record_native(
            id,
            stored.report.scope.output_encoding,
            stored.report.native_discrepancy,
        );
    }
    Ok(BundleWeights::new(basis))
}

fn binding(revision: &StoredRealizationRevision, role: ArtifactRole) -> Option<&ArtifactBinding> {
    revision
        .artifacts
        .iter()
        .find(|binding| binding.role == role)
}

fn read(
    config: &WorkerConfig,
    binding: &ArtifactBinding,
    blobs: &mut Vec<ArtifactBlob>,
) -> std::result::Result<(), BundleExclusionReason> {
    let hash = binding.sha256.to_hex();
    if blobs.iter().any(|blob| blob.name.as_str() == hash.as_str()) {
        return Ok(());
    }
    let path = config.blobs.join(&hash);
    let bytes = std::fs::read(&path).map_err(|_| BundleExclusionReason::IncompatibleRevision)?;
    if db::hex(&Sha256::digest(&bytes)) != hash {
        return Err(BundleExclusionReason::IncompatibleRevision);
    }
    let name =
        ArtifactName::new(hash.clone()).map_err(|_| BundleExclusionReason::IncompatibleRevision)?;
    blobs.push(ArtifactBlob::new(name, bytes));
    Ok(())
}

struct SimChoice {
    revisions: Vec<StoredRealizationRevision>,
    qualified: Option<usize>,
    experimental: Option<usize>,
    missing_response: bool,
}

impl SimChoice {
    fn absence(&self) -> BundleExclusionReason {
        if self.missing_response {
            BundleExclusionReason::NoControlResponse
        } else if self.revisions.is_empty() {
            BundleExclusionReason::NoPublishedRealization
        } else {
            BundleExclusionReason::IncompatibleRevision
        }
    }
}

async fn select(
    conn: &mut SqliteConnection,
    body: &BodyId,
    epoch: u32,
    sim: &SimKey,
    family: &LookId,
    body_state_version: BodyStateVersion,
) -> Result<SimChoice> {
    let subject = looklab_schema::SubjectKey::for_realization(&BodyRealizationId {
        body: body.clone(),
        epoch: ControlEpochId::new(epoch),
        native_sim: sim.clone(),
    });
    let projections =
        model_store::current_projections(conn, &subject, ProjectionUse::QualifiedMatch).await?;
    let served: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT s.\"use\", r.target_version, r.version
         FROM model_effective_bundle_sims s
         JOIN model_realization_revisions r ON r.id = s.realization_id
         WHERE s.subject_key = ? AND r.family = ?",
    )
    .bind(subject.as_str())
    .bind(family.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let served = served
        .into_iter()
        .map(|(use_, target, revision)| {
            let use_ = ProjectionUse::parse(&use_)
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            Ok((use_, (target, revision)))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut choice = SimChoice {
        revisions: model_store::realization_revisions(conn, Some(&subject)).await?,
        qualified: None,
        experimental: None,
        missing_response: false,
    };
    choice
        .revisions
        .sort_by_key(|revision| (revision.target.version, revision.version));
    for (index, revision) in choice.revisions.iter().enumerate().rev() {
        if revision.target.family != *family
            || revision.body_state_version != body_state_version
            || !revision.selectable_candidate()
        {
            continue;
        }
        if binding(revision, ArtifactRole::ControlResponse).is_none() {
            choice.missing_response = true;
            continue;
        }
        let published = PublishedTargetId::from(&revision.target);
        if !model_store::target_eligibility(conn, &published)
            .await?
            .is_some_and(|eligibility| eligibility.status == TargetEligibilityStatus::Eligible)
        {
            continue;
        }
        let version = (
            i64::from(revision.target.version.get()),
            i64::from(revision.version.get()),
        );
        let older_than_served = |use_: ProjectionUse| {
            served
                .iter()
                .any(|(scope, served)| *scope == use_ && *served > version)
        };
        if choice.experimental.is_none() && !older_than_served(ProjectionUse::ExperimentalMatch) {
            choice.experimental = Some(index);
        }
        if choice.qualified.is_none() && !older_than_served(ProjectionUse::QualifiedMatch) {
            for projection in &projections {
                if projection.capability == QualificationCapability::ControlsMatching
                    && projection.applicability.is_current()
                    && matches!(&projection.selected_candidate,
                        Some(ModelVersionId::BodyRealization { realization })
                            if RealizationRevisionId::for_version(realization) == revision.id)
                    && model_store::qualified_selection(
                        conn,
                        &subject,
                        projection.capability,
                        &projection.scope_key,
                    )
                    .await?
                    .is_some()
                {
                    choice.qualified = Some(index);
                    break;
                }
            }
        }
        if choice.qualified.is_some() && choice.experimental.is_some() {
            break;
        }
    }
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use looklab_schema::{
        BodyRealizationVersionId, BodyStatePins, BodyStateRecord, BodyStateStage, CalibrationLane,
        CandidateSafety, EligibilitySnapshotId, FamilyTargetId, LookId, PublishedSchemaSnapshot,
        RealizationStatus, SafetyCheck, SimKey, TargetBasis, TargetEligibility, TargetVersion,
    };
    use looklab_server::model_store::RealizationStage;
    use sqlx::SqliteConnection;

    use super::*;

    fn blob(config: &WorkerConfig, role: ArtifactRole, bytes: &[u8]) -> ArtifactBinding {
        let sha256 = digest(bytes).expect("digest");
        std::fs::write(config.blobs.join(sha256.to_hex()), bytes).expect("artifact");
        ArtifactBinding { sha256, role }
    }

    async fn eligible_family(
        conn: &mut SqliteConnection,
        family: LookId,
        version: u32,
    ) -> FamilyTargetId {
        let target = FamilyTargetId {
            family,
            version: TargetVersion::new(version).expect("target version"),
        };
        sqlx::query(
            "INSERT INTO look_versions (id, look, version, status, created_at)
             VALUES (?, ?, ?, 'published', 0)",
        )
        .bind(target.to_key())
        .bind(target.family.as_str())
        .bind(i64::from(target.version.get()))
        .execute(&mut *conn)
        .await
        .expect("family target");
        model_store::record_target_eligibility(
            conn,
            &TargetEligibility {
                id: EligibilitySnapshotId::from_digest([0; 32]),
                target: PublishedTargetId::from(&target),
                basis: TargetBasis::NativeFamily,
                artifacts: Vec::new(),
                base_pin: None,
                support_uncertainty_source: None,
                status: TargetEligibilityStatus::Eligible,
                reasons: Vec::new(),
                dependencies: Vec::new(),
            },
            0,
        )
        .await
        .expect("target eligibility");
        target
    }

    async fn pin_realization(
        pool: &SqlitePool,
        realization: &BodyRealizationId,
        target: &FamilyTargetId,
        body_state_version: BodyStateVersion,
        artifacts: &[ArtifactBinding],
        estimator: model_store::RealizationEstimator,
    ) -> RealizationRevisionId {
        let mut conn = pool.acquire().await.expect("connection");
        let (_, version) =
            model_store::reserve_realization_version(&mut conn, realization, target, 0)
                .await
                .expect("realization reservation");
        model_store::insert_realization_revision(
            &mut conn,
            &model_store::NewRealizationRevision {
                subject: realization,
                version,
                stage: RealizationStage::Recipe,
                estimator,
                target,
                body_state_version,
                input_transform_version: 1,
                realization_params_version: version.get(),
                control_response_version: 1,
                clip_k: 1.0,
                fit_sample_counts: None,
                status: if estimator == model_store::RealizationEstimator::Diagnostic {
                    RealizationStatus::Diagnostic
                } else {
                    RealizationStatus::Candidate
                },
                status_reason: None,
                safety: CandidateSafety {
                    numerical: SafetyCheck::Passed,
                    release_gates: SafetyCheck::Passed,
                },
                artifacts,
                dependencies: &[],
            },
            0,
        )
        .await
        .expect("realization revision");
        RealizationRevisionId::for_version(&BodyRealizationVersionId {
            realization: realization.clone(),
            version,
            target: target.clone(),
        })
    }

    #[tokio::test]
    async fn bundle_publishes_only_realizations_pinned_to_its_exact_body_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config =
            WorkerConfig::new(dir.path().join("looklab.sqlite3"), dir.path().join("blobs"));
        std::fs::create_dir(&config.blobs).expect("blob dir");
        let pool = looklab_server::open_database(&config.db)
            .await
            .expect("database");
        let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let body = BodyId::new("fujifilm/x-t5").expect("body");
        let epoch = ControlEpochId::new(1);
        let realization = |native_sim| BodyRealizationId {
            body: body.clone(),
            epoch,
            native_sim: SimKey::new(native_sim).expect("native sim"),
        };
        let classic = realization("classic_chrome");
        let provia = realization("provia");
        let sepia = realization("sepia");
        let old = BodyStateVersion::new(1).expect("old body state");
        let pins = BodyStatePins {
            profile: None,
            input_transform: blob(&config, ArtifactRole::InputTransform, b"transform"),
            body_params: blob(
                &config,
                ArtifactRole::BodyRealizationParams,
                b"body parameters",
            ),
            gauge: blob(&config, ArtifactRole::Gauge, b"gauge"),
        };
        let artifacts = [
            blob(&config, ArtifactRole::Look, b"look"),
            blob(&config, ArtifactRole::ControlResponse, b"response"),
            blob(
                &config,
                ArtifactRole::RealizationParams,
                b"realization parameters",
            ),
        ];
        let mut conn = pool.acquire().await.expect("connection");
        model_store::insert_body_state(
            &mut conn,
            &BodyStateRecord {
                body: body.clone(),
                version: old,
                stage: BodyStateStage::Published,
                pins: pins.clone(),
                dependencies: Vec::new(),
            },
            &[],
            0,
        )
        .await
        .expect("old body state");
        let classic_target =
            eligible_family(&mut conn, LookId::new("classic-chrome").expect("family"), 2).await;
        let provia_target =
            eligible_family(&mut conn, LookId::new("provia").expect("family"), 1).await;
        let sepia_target =
            eligible_family(&mut conn, LookId::new("sepia").expect("family"), 1).await;
        let legacy = eligible_family(&mut conn, classic_target.family.clone(), 1).await;
        let sources = crate::source_identity::sources().storage();
        model_store::sync_active_numerical_sources(&mut conn, &sources, 1)
            .await
            .expect("numerical sources");
        let provenance = model_store::CalibrationProvenance {
            sources,
            effective_options: Sha256Hex::from_bytes([1; 32]),
            stationarity_upper: model_store::StationarityUpperNats::new(0.0005)
                .expect("certificate"),
            gauge_designation: None,
        };
        let members = BTreeSet::from([model_store::CalibrationMember {
            family: classic_target.family.clone(),
            realization: classic.clone(),
        }]);
        let bodies = std::collections::BTreeMap::from([(
            body.clone(),
            model_store::CalibrationBodyPins {
                input_transform_version: looklab_publish::InputTransformVersion::new(1).unwrap(),
                schema: PublishedSchemaSnapshot::new(body.clone(), 1),
                artifacts: pins,
            },
        )]);
        let write = model_store::NewCalibrationVersion {
            lane: CalibrationLane::Seed,
            members: &members,
            bodies: &bodies,
            body_evidence: &std::collections::BTreeMap::from([(
                body.clone(),
                model_store::CalibrationBodyEvidence {
                    families: BTreeSet::from([classic_target.family.clone()]),
                    alternative_sims: BTreeSet::from([provia.native_sim.clone()]),
                },
            )]),
            input_digest: model_store::CalibrationInputDigest(Sha256Hex::from_bytes([2; 32])),
            payload: model_store::CalibrationPayloadHash(Sha256Hex::from_bytes([3; 32])),
            capture_ids: &[],
            provenance: &provenance,
            evidence: &model_store::EvidenceMembership::default(),
            dependencies: &[],
        };
        let dependencies: Vec<_> = model_store::calibration_input_dependencies(&write)
            .unwrap()
            .into_iter()
            .collect();
        let observation = model_store::observe_dependency_snapshot(&mut conn, &dependencies, 1)
            .await
            .unwrap();
        let calibration =
            model_store::create_calibration_version(&mut conn, &write, &observation, 1)
                .await
                .expect("certified calibration");
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                CalibrationLane::Seed,
                &BTreeSet::new(),
                &BTreeSet::from([calibration]),
            )
            .await
            .unwrap()
        );
        assert!(
            model_store::bind_family_calibration(&mut conn, &classic_target, calibration, 1)
                .await
                .expect("target calibration")
        );
        let current = model_store::calibration_body_state(&mut conn, calibration, &body)
            .await
            .unwrap()
            .expect("calibrated body state");
        drop(conn);
        use model_store::RealizationEstimator::{Conditional, Diagnostic, FamilyUpdate};
        pin_realization(&pool, &classic, &legacy, old, &artifacts, Conditional).await;
        pin_realization(&pool, &sepia, &sepia_target, old, &artifacts, Conditional).await;
        pin_realization(
            &pool,
            &classic,
            &classic_target,
            current,
            &artifacts,
            Conditional,
        )
        .await;
        let provia_id = pin_realization(
            &pool,
            &provia,
            &provia_target,
            current,
            &artifacts,
            Conditional,
        )
        .await;

        let record = async || {
            let mut conn = pool.acquire().await.expect("connection");
            let records = record_epoch_revisions(
                &mut conn,
                &config,
                0,
                &snapshot,
                &body,
                epoch.get(),
                current,
            )
            .await
            .expect("record bundle");
            let id = records
                .iter()
                .find(|(_, scope)| *scope == SelectionScope::Experimental)
                .expect("publishable bundle")
                .0;
            model_store::bundle_revision(&mut conn, &id)
                .await
                .expect("read bundle")
                .expect("stored bundle")
                .revision
        };
        let partial = record().await;
        assert_eq!(partial.body_state_version, current);
        assert_eq!(partial.sims.len(), 1);
        assert_eq!(partial.sims[0].native_sim, provia.native_sim);
        assert_eq!(partial.sims[0].realization, provia_id);
        assert_eq!(partial.sims[0].realization_params_version, 1);
        assert_eq!(partial.body_realization_params_version, current.get());
        assert!(partial.excluded.iter().any(|entry| {
            entry.native_sim == sepia.native_sim
                && entry.reason == BundleExclusionReason::IncompatibleRevision
        }));
        assert!(partial.excluded.iter().any(|entry| {
            entry.native_sim == classic.native_sim
                && entry.reason == BundleExclusionReason::IncompatibleRevision
        }));

        let classic_id = pin_realization(
            &pool,
            &classic,
            &classic_target,
            current,
            &artifacts,
            FamilyUpdate,
        )
        .await;
        pin_realization(
            &pool,
            &classic,
            &classic_target,
            current,
            &artifacts,
            Conditional,
        )
        .await;
        pin_realization(
            &pool,
            &classic,
            &classic_target,
            current,
            &artifacts,
            Diagnostic,
        )
        .await;
        let complete = record().await;
        assert_eq!(complete.body_state_version, current);
        assert_eq!(complete.sims.len(), 2);
        assert_eq!(complete.body_realization_params_version, current.get());
        assert!(complete.sims.iter().any(|entry| {
            entry.native_sim == classic.native_sim
                && entry.realization == classic_id
                && entry.realization_params_version == 3
        }));
        assert!(complete.sims.iter().any(|entry| {
            entry.native_sim == provia.native_sim
                && entry.realization == provia_id
                && entry.realization_params_version == 1
        }));
        assert!(complete.excluded.iter().any(|entry| {
            entry.native_sim == sepia.native_sim
                && entry.reason == BundleExclusionReason::IncompatibleRevision
        }));
        assert!(
            !complete
                .excluded
                .iter()
                .any(|entry| entry.native_sim == classic.native_sim)
        );
    }
}
