// SPDX-License-Identifier: AGPL-3.0-or-later
//! Production common-family and body-realization fitting. A camera-local fit
//! never becomes a family target, and experimental evidence cannot enter a cohort.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use tracing::Instrument as _;

use looklab_body::{Cct, Delta6, InputTransform, TransformVersion};
use looklab_export::card::{CardMeta, CardOptions, card_status, write_card};
use looklab_export::checked_appearance;
use looklab_fit::gauge::{ComponentGauge, WbModeClass};
use looklab_fit::hierarchical::{
    BodyData, BodyParameters, BodyPin, BodyResume, BodyWarmStart, FamilyData, FamilyFirmwareId,
    FamilyMode, FirmwareId, GaugeScope, HierImage, HierInput, HierOptions, HierState,
    NativeEndpoint, NativeEndpointFamilyClip, NativeEndpointResidualMask, NativeStageMemo,
    RealizationData, RealizationWarmStart, certify_native_endpoint, fit_hierarchical,
    fit_hierarchical_from_native_stage, fit_realizations, native_stage_digest,
};
use looklab_fit::{
    ExposureGauge, ExposureModeId, FitOptions, ImageIntent, ImageNuisances, ImageProjection,
    PreviousSupport, ProbeUncertainty, firmware_images, post_clip,
};
use looklab_model::file::{BodyProvenance, Provenance, RootProvenance, identity};
use looklab_model::realization::{ControlResponseModel, ControlValue, Settings, encode_crm};
use looklab_model::{
    CameraRendering, Density, Look, LookDocument, ProbeCovariance, ProbeId, ProbeScalars,
    UncertaintyData,
};
use looklab_publish::{
    BodyUse, CARD_ARTIFACT, PREVIEW_LUT_ARTIFACT, ProvenanceSummary, RELEASE_ARTIFACT,
    bake_preview_lut,
};
use looklab_schema::{
    Affects, ArtifactBinding, ArtifactRole, AssessmentOutcome, BodyRealizationId, BodyStatePins,
    BodyStateRecord, BodyStateStage, BodyStateVersion, CandidateSafety, CohortBasis, CohortMember,
    CohortRole, ContributionRef, Control, ControlEpochId, ControlType, DependencyGeneration,
    DependencyKind, DependencyRef, DependencyTarget, Epoch, EvidenceRequest, EvidenceRequestKind,
    ExposureModeKey, ExposureModeOffset, FamilyHead, FamilyTargetId, FirmwareOffset, GaugeId,
    IdentityResolutionRef, ImageRef, LookId, MatchParams, MatchParamsFormat,
    MatchRealizationParams, MatchStage, MatchTransform, ModelReportId, ModelSubject,
    ModelVersionId, PendingGeneration, ProbeSetId, ProfileId, ProjectionUse,
    PublishedSchemaSnapshot, PublishedTargetId, QualificationCapability, RealizationRevisionId,
    RealizationStatus, RealizationVersion, SafetyCheck, ScopeKey, Sha256Hex, StandingRef,
    SubjectKey, TargetBasis, TargetEligibility, TargetEligibilityStatus, TargetVersion, WbModeKey,
    WbModeOffset,
};
use looklab_server::admin::{self, ManifestArtifact};
use looklab_server::model_store::{
    self, AcceptedFamilyVersionStatus, EvidenceBlob, EvidenceGroupId, EvidenceMembership,
    EvidenceRole as StoredEvidenceRole, ExpectedSelection, FamilyCohortState, FitCheckpoint,
    JobLease, NativeStageKey, NewRealizationRevision, RealizationEstimator, RealizationSelection,
    RealizationStage, SelectionOutcome, SelectionRef,
};
use looklab_server::{BlobError, BlobHash, BlobStore, ContributionId, CredentialId, FsBlobStore};
use looklab_trust::{
    DriftGateReport, GateInput, GateKind, GateReport, GatedUnion,
    ProbeEstimate as TrustProbeEstimate, ProbeSupport as TrustProbeSupport, Reputation,
    ReputationUpdate, RootGateReport, RootObservation, Standing, Tier, TrustParams, VersionId,
    VersionProbes, gate_reanchor, gate_release,
};
use looklab_upload::{BodyId as UploadBodyId, LookSlug};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use crate::assessment::PinnedModes;
use crate::body::TransformDir;
use crate::bundle;
use crate::clock::{now_unix, rfc3339};
use crate::config::WorkerConfig;
use crate::db::{self, ImageId, ImageOutcome};
use crate::error::{Result, WorkerError};
use crate::jobs::{JobId, JobKind, JobOwnership, JobPayload};
use crate::model_assessment::diagnostics::{
    CameraLocalDiagnostics, DIAGNOSTIC_FIT_FORMAT, DIAGNOSTIC_FORMAT, DiagnosticBudget,
    DiagnosticProbe, DiagnosticSource,
};
use crate::pool::{EvidenceRole, EvidenceScope, LookPool, PoolImage};
use crate::refit::{
    GaugeConvention, GaugeDesignationUse, GaugeReanchor, HeldOutRefit, LOOK_ARTIFACT, RefitOutcome,
    ReleaseRecord, ReleaseTarget, StoredProbe,
};
use crate::roots::{self, RootData};
use crate::source_identity;
use crate::weights::{self, ConsistencyScores, WeightedFamily};

pub const PARTITION_POLICY: &str = "looklab-group-partition/1";

const FAMILY_BLOCK: &str = "family";
const REALIZATION_BLOCK: &str = "realization";
const PROBE_SET: &str = "v1";

/// The fitter class for an observation whose WB mode was not observed. It is
/// never serialized into published match parameters.
const UNKNOWN_WB_CLASS: WbModeClass = WbModeClass(u32::MAX);

#[derive(Debug, Clone)]
struct AdmissionBinding {
    candidate: ModelVersionId,
}

#[derive(Debug, Clone)]
struct ScopeMember {
    body: UploadBodyId,
    realization: BodyRealizationId,
    scope: EvidenceScope,
    admission: Option<AdmissionBinding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanKind {
    Seed,
    SeedAdvance,
    Qualified,
}

struct FamilyPlan {
    family: LookSlug,
    family_id: LookId,
    head: Option<FamilyHead>,
    kind: PlanKind,
    members: Vec<ScopeMember>,
    nonmembers: Vec<ScopeMember>,
    missing: Vec<String>,
    cohort_report: Option<ModelReportId>,
}

struct TouchedEpoch {
    body: UploadBodyId,
    epoch: u32,
    snapshot_version: u64,
    snapshot_root: PathBuf,
    published_state_version: BodyStateVersion,
}

#[derive(Serialize)]
struct StoredFitProvenance<'a> {
    crm: Option<&'a ControlResponseModel>,
    control_response: Option<&'a ControlResponseProvenance>,
    membership: &'a EvidenceMembership,
    state: StoredFirmware<'a>,
}

#[derive(Serialize)]
struct StoredFirmware<'a> {
    firmware: &'a [(FamilyFirmwareId, [f64; 2])],
}

#[derive(Deserialize)]
struct PinnedFirmware {
    state: PinnedFirmwareState,
}

#[derive(Deserialize)]
struct PinnedFirmwareState {
    firmware: Vec<(FamilyFirmwareId, [f64; 2])>,
}

#[derive(Serialize)]
struct NativeFitSummary {
    clip_k: f64,
}

/// The admitted images of one realization whose settings inform its control response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ControlEvidence {
    native: BTreeSet<ImageId>,
    recipe: BTreeSet<ImageId>,
}

impl ControlEvidence {
    fn is_empty(&self) -> bool {
        self.native.is_empty() && self.recipe.is_empty()
    }
}

/// The evidence a revision's control-response stage ran on, and whether that stage fitted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ControlResponseProvenance {
    evidence: ControlEvidence,
    fitted_from_evidence: bool,
    /// Look-affecting controls whose default no image stated: the reference-settings
    /// rendering is extrapolated through the CRM for them, not measured.
    #[serde(default)]
    unsupported_at_reference: Vec<looklab_schema::ControlKey>,
}

/// A CRM not fitted from control evidence is withheld.
fn published_control_response(
    crm: Option<ControlResponseModel>,
    evidence: &ControlEvidence,
    fitted_from_evidence: bool,
) -> (
    Option<ControlResponseModel>,
    Option<ControlResponseProvenance>,
) {
    if evidence.is_empty() {
        return (None, None);
    }
    let fitted_from_evidence = fitted_from_evidence && crm.is_some();
    let crm = crm.filter(|_| fitted_from_evidence);
    let unsupported_at_reference = crm
        .as_ref()
        .map(|crm| crm.support.unsupported_at_reference())
        .unwrap_or_default();
    (
        crm,
        Some(ControlResponseProvenance {
            evidence: evidence.clone(),
            fitted_from_evidence,
            unsupported_at_reference,
        }),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GaugeArtifact {
    designated: UploadBodyId,
    exposure_mode: u32,
    wb_mode: u32,
    #[serde(default)]
    inventory: Option<BodyModes>,
    anchored_delta: bool,
    gauge: f64,
    convention: GaugeConvention,
}

#[derive(Default)]
struct Lineage {
    gauge: Option<SavedGauge>,
    qualified: bool,
    body_state: BTreeMap<UploadBodyId, (BodyStateVersion, Sha256Hex, u32)>,
    body_stage: BTreeMap<UploadBodyId, BodyStateStage>,
    /// The published-stage body state of the component fit behind each qualified body state.
    published_body_state: BTreeMap<UploadBodyId, BodyStateVersion>,
    selected_body_states: BTreeMap<UploadBodyId, BodyStateVersion>,
    selected_revisions: BTreeMap<BodyRealizationId, looklab_schema::RealizationRevisionId>,
    authoritative_missing: BTreeSet<BodyRealizationId>,
}

struct TargetSnapshot {
    look: Look,
    record: ReleaseRecord,
    document: Vec<u8>,
}

struct PersistedBody {
    native: Option<BodyStateVersion>,
    published: BodyStateVersion,
    gauge: Sha256Hex,
    transform_version: u32,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
struct BodyModes {
    exposure: BTreeMap<ExposureModeId, ExposureModeKey>,
    wb: BTreeMap<WbModeClass, WbModeKey>,
}

#[derive(Clone, Debug)]
struct SavedGauge {
    inventory: BodyModes,
    gauge: ComponentGauge,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCheckpoint {
    state: HierState,
    inventories: BTreeMap<UploadBodyId, BodyModes>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredNativeEndpoint {
    checkpoint: StoredCheckpoint,
    family_clips: Vec<NativeEndpointFamilyClip>,
    residual_masks: Vec<NativeEndpointResidualMask>,
}

impl StoredNativeEndpoint {
    fn load(path: &std::path::Path) -> Result<Self> {
        Ok(serde_json::from_reader(std::fs::File::open(path)?)?)
    }

    fn rebind(mut self, modes: &mut BTreeMap<UploadBodyId, BodyModes>) -> Result<NativeEndpoint> {
        let bodies: BTreeSet<_> = self
            .checkpoint
            .state
            .bodies
            .iter()
            .map(|body| body.id.clone())
            .collect();
        if bodies != self.checkpoint.inventories.keys().cloned().collect() {
            return Err(WorkerError::Data(
                "native endpoint mode inventories do not match its bodies".to_owned(),
            ));
        }
        if self.residual_masks.len() != self.checkpoint.state.families.len()
            || self.checkpoint.state.families.iter().any(|family| {
                let mut masks = self
                    .residual_masks
                    .iter()
                    .filter(|mask| mask.target == family.target);
                !matches!(masks.next(), Some(mask) if mask.lambdas == family.lambdas)
                    || masks.next().is_some()
            })
        {
            return Err(WorkerError::Data(
                "native endpoint residual masks do not match checkpoint targets and lambdas"
                    .to_owned(),
            ));
        }
        rebind_hier_state(
            &mut self.checkpoint.state,
            &self.checkpoint.inventories,
            modes,
        )?;
        Ok(NativeEndpoint {
            state: self.checkpoint.state,
            family_clips: self.family_clips,
            residual_masks: self.residual_masks,
        })
    }
}

struct Partition {
    assessment: BTreeSet<EvidenceGroupId>,
    training_groups: BTreeSet<EvidenceGroupId>,
}

/// Fit every dirty or explicitly requested family and realization.
pub async fn run(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[UploadBodyId],
    ownership: &JobOwnership,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    run_inner(db_pool, config, bodies, ownership, false, None).await
}

/// Bypasses the unchanged-fingerprint shortcut for moderator revert requests.
pub async fn run_forced(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let requests = db::pending_refit_requests(db_pool).await?;
    let looks: BTreeSet<LookSlug> = requests
        .iter()
        .map(|request| request.look.clone())
        .collect();
    let outcomes = run_inner(db_pool, config, &[], ownership, true, Some(looks)).await?;
    for request in requests {
        db::clear_refit_request(db_pool, &request.look, request.generation).await?;
    }
    Ok(outcomes)
}

/// Enqueues a refit for unconsumed per-subject generations; queued work only
/// coalesces when it covers every pending subject's body.
pub async fn enqueue_pending(
    db_pool: &SqlitePool,
    _config: &WorkerConfig,
    now: i64,
) -> Result<Option<JobId>> {
    let mut tx = db_pool.begin_with("BEGIN IMMEDIATE").await?;
    let pending: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT p.subject_key, s.body FROM model_pending_work p
         JOIN model_subjects s ON s.key = p.subject_key
         LEFT JOIN model_pending_consumption c ON c.subject_key = p.subject_key
         WHERE p.generation > COALESCE(c.generation, 0)",
    )
    .fetch_all(&mut *tx)
    .await?;
    if pending.is_empty() {
        tx.commit().await?;
        return Ok(None);
    }
    let pending_bodies: BTreeSet<UploadBodyId> = pending
        .iter()
        .filter_map(|(_, body)| body.as_ref())
        .filter_map(|body| UploadBodyId::new(body).ok())
        .collect();
    let requires_all = pending.iter().any(|(_, body)| body.is_none());
    let payloads: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM jobs WHERE kind = ? AND status = 'queued'")
            .bind(JobKind::NightlyRefit.as_str())
            .fetch_all(&mut *tx)
            .await?;
    for payload in payloads {
        let Ok(JobPayload::NightlyRefit { bodies }) =
            JobPayload::decode(&JobKind::NightlyRefit, &payload)
        else {
            continue;
        };
        let covers = if bodies.is_empty() {
            true
        } else {
            !requires_all && pending_bodies.iter().all(|body| bodies.contains(body))
        };
        if covers {
            tx.commit().await?;
            return Ok(None);
        }
    }
    let (kind, payload) = JobPayload::NightlyRefit { bodies: Vec::new() }.encode()?;
    let id = crate::jobs::insert(&mut tx, &kind, &payload, now).await?;
    tx.commit().await?;
    Ok(Some(id))
}

fn native_group_count<'a>(pools: impl IntoIterator<Item = &'a LookPool>) -> Result<usize> {
    let mut groups = BTreeSet::new();
    for pool in pools {
        for image in &pool.images {
            if image.role == EvidenceRole::Native && image.is_eligible() {
                groups.insert(evidence_group(image)?);
            }
        }
    }
    Ok(groups.len())
}

struct ObservedPlan {
    family: PendingGeneration,
    members: BTreeMap<BodyRealizationId, PendingGeneration>,
}

async fn observe_plan(db_pool: &SqlitePool, plan: &FamilyPlan) -> Result<ObservedPlan> {
    let mut conn = db_pool.acquire().await?;
    let family = SubjectKey::for_family(&plan.family_id);
    let family = model_store::pending_generation(&mut conn, &family).await?;
    let mut members = BTreeMap::new();
    for member in plan.members.iter().chain(plan.nonmembers.iter()) {
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        members.insert(
            member.realization.clone(),
            model_store::pending_generation(&mut conn, &subject).await?,
        );
    }
    Ok(ObservedPlan { family, members })
}

async fn ack_observed_plans(
    db_pool: &SqlitePool,
    plans: &[&FamilyPlan],
    observed: &BTreeMap<LookId, ObservedPlan>,
    now: i64,
) -> Result<()> {
    for plan in plans {
        if let Some(entry) = observed.get(&plan.family_id) {
            ack_observed_plan(db_pool, plan, entry, now).await?;
        }
    }
    Ok(())
}

async fn ack_observed_plan(
    db_pool: &SqlitePool,
    plan: &FamilyPlan,
    observed: &ObservedPlan,
    now: i64,
) -> Result<()> {
    let mut conn = db_pool.acquire().await?;
    model_store::register_subject(
        &mut conn,
        &ModelSubject::SharedFamily {
            family: plan.family_id.clone(),
        },
        now,
    )
    .await?;
    ack_pending(
        &mut conn,
        &SubjectKey::for_family(&plan.family_id),
        observed.family,
        now,
    )
    .await?;
    for member in plan.members.iter().chain(plan.nonmembers.iter()) {
        if let Some(generation) = observed.members.get(&member.realization) {
            let subject = ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            }
            .key();
            ack_pending(&mut conn, &subject, *generation, now).await?;
        }
    }
    Ok(())
}

async fn ack_subject_generation(
    db_pool: &SqlitePool,
    subject: &SubjectKey,
    generation: PendingGeneration,
    now: i64,
) -> Result<()> {
    let mut conn = db_pool.acquire().await?;
    ack_pending(&mut conn, subject, generation, now).await
}

fn body_display_names(
    snapshot_root: &std::path::Path,
    members: &[ScopeMember],
) -> BTreeMap<UploadBodyId, String> {
    let data = crate::body::DataDir::new(snapshot_root);
    members
        .iter()
        .map(|member| {
            let name = data
                .load(&member.body)
                .map(|resources| format!("{} {}", resources.body.make, resources.body.model))
                .unwrap_or_else(|_| member.body.as_str().to_owned());
            (member.body.clone(), name)
        })
        .collect()
}

async fn note_missing_capture_groups(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
    members: &[ScopeMember],
    names: &BTreeMap<UploadBodyId, String>,
    count: usize,
    now: i64,
) -> Result<()> {
    let observed = Some(u32::try_from(count).unwrap_or(u32::MAX));
    let name_of = |body: &UploadBodyId| {
        names
            .get(body)
            .cloned()
            .unwrap_or_else(|| body.as_str().to_owned())
    };
    for member in members {
        let subject_model = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        };
        let subject = subject_model.key();
        model_store::register_subject(conn, &subject_model, now).await?;
        if count < 2 {
            let needed = if count == 0 {
                "An independent capture from a different scene is needed"
            } else {
                "A second independent capture from a different scene is needed"
            };
            let detail = format!(
                "{}: {count} independent RAW capture(s) exist. {needed} to check the look against photos it was not fitted to. One RAW re-rendered to several film simulations counts as one capture.",
                name_of(&member.body),
            );
            model_store::record_active_evidence_request(
                conn,
                &subject,
                QualificationCapability::NativePrediction,
                &EvidenceRequest {
                    kind: EvidenceRequestKind::MissingIndependentCaptures,
                    detail,
                },
                observed,
                now,
            )
            .await?;
        } else {
            model_store::resolve_active_evidence_request(
                conn,
                &subject,
                EvidenceRequestKind::MissingIndependentCaptures,
            )
            .await?;
        }
    }
    let family_model = ModelSubject::SharedFamily {
        family: family.clone(),
    };
    let family_subject = family_model.key();
    model_store::register_subject(conn, &family_model, now).await?;
    if count < 2 {
        let bodies: Vec<String> = members
            .iter()
            .map(|member| name_of(&member.body))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let bodies = if bodies.is_empty() {
            "the supported body".to_owned()
        } else {
            bodies.join(", ")
        };
        let captures = if count == 1 {
            "1 independent RAW capture exists".to_owned()
        } else {
            format!("{count} independent RAW captures exist")
        };
        let needed = if count == 0 {
            "An independent capture from a different scene is needed"
        } else {
            "A second independent capture from a different scene is needed"
        };
        let detail = format!(
            "{bodies}: {captures}. {needed} to check the look against photos it was not fitted to. One RAW re-rendered to several film simulations counts as one capture."
        );
        model_store::record_active_evidence_request(
            conn,
            &family_subject,
            QualificationCapability::NativePrediction,
            &EvidenceRequest {
                kind: EvidenceRequestKind::MissingIndependentCaptures,
                detail,
            },
            observed,
            now,
        )
        .await?;
    } else {
        model_store::resolve_active_evidence_request(
            conn,
            &family_subject,
            EvidenceRequestKind::MissingIndependentCaptures,
        )
        .await?;
    }
    Ok(())
}

async fn ack_pending(
    conn: &mut sqlx::SqliteConnection,
    subject: &SubjectKey,
    generation: PendingGeneration,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_pending_consumption (subject_key, generation, consumed_at)
         VALUES (?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET generation = MAX(model_pending_consumption.generation, excluded.generation),
             consumed_at = excluded.consumed_at",
    )
    .bind(subject.as_str())
    .bind(i64::try_from(generation.get()).unwrap_or(i64::MAX))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

struct PendingObservation {
    subject: SubjectKey,
    body: Option<UploadBodyId>,
    family: Option<LookSlug>,
    generation: PendingGeneration,
}

async fn observe_pending(db_pool: &SqlitePool) -> Result<Vec<PendingObservation>> {
    Ok(sqlx::query(
        "SELECT p.subject_key, s.body, s.family, p.generation FROM model_pending_work p
         JOIN model_subjects s ON s.key = p.subject_key
         LEFT JOIN model_pending_consumption c ON c.subject_key = p.subject_key
         WHERE p.generation > COALESCE(c.generation, 0)",
    )
    .try_map(|row: sqlx::sqlite::SqliteRow| {
        let subject = SubjectKey::new(row.try_get::<String, _>("subject_key")?)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        let body = row
            .try_get::<Option<&str>, _>("body")?
            .map(UploadBodyId::new)
            .transpose()
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        let family = row
            .try_get::<Option<&str>, _>("family")?
            .map(LookSlug::new)
            .transpose()
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        let generation = PendingGeneration::new(
            u64::try_from(row.try_get::<i64, _>("generation")?)
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        );
        Ok(PendingObservation {
            subject,
            body,
            family,
            generation,
        })
    })
    .fetch_all(db_pool)
    .await?)
}

async fn ack_unplanned_pending(
    db_pool: &SqlitePool,
    pending: &[PendingObservation],
    plans: &[FamilyPlan],
    bodies: &[UploadBodyId],
    looks: Option<&BTreeSet<LookSlug>>,
    now: i64,
) -> Result<()> {
    let mut represented: BTreeSet<String> = BTreeSet::new();
    for plan in plans {
        represented.insert(SubjectKey::for_family(&plan.family_id).as_str().to_owned());
        for member in plan.members.iter().chain(plan.nonmembers.iter()) {
            represented.insert(
                ModelSubject::BodyRealization {
                    realization: member.realization.clone(),
                }
                .key()
                .as_str()
                .to_owned(),
            );
        }
    }
    let scoped = !bodies.is_empty() || looks.is_some();
    let mut conn = db_pool.acquire().await?;
    for observation in pending {
        if represented.contains(observation.subject.as_str()) {
            continue;
        }
        if scoped {
            let body_examined = observation
                .body
                .as_ref()
                .is_some_and(|body| bodies.contains(body));
            let look_examined = observation
                .family
                .as_ref()
                .is_some_and(|family| looks.is_some_and(|looks| looks.contains(family)));
            if !body_examined && !look_examined {
                continue;
            }
        }
        ack_pending(&mut conn, &observation.subject, observation.generation, now).await?;
    }
    Ok(())
}

async fn run_inner(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[UploadBodyId],
    ownership: &JobOwnership,
    force: bool,
    only_looks: Option<BTreeSet<LookSlug>>,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let pending = observe_pending(db_pool).await?;
    let plans = discover(db_pool, config, bodies).await?;
    let (snapshot_version, snapshot_root) =
        crate::body::published_snapshot(db_pool, config).await?;
    let plans: Vec<FamilyPlan> = plans
        .into_iter()
        .filter(|plan| {
            only_looks
                .as_ref()
                .is_none_or(|looks| looks.contains(&plan.family))
        })
        .collect();
    let components = group_components(&plans);
    if config.native_endpoint.is_some()
        && (components.len() != 1
            || components[0]
                .iter()
                .filter(|plan| !plan.members.is_empty())
                .count()
                < 2
            || plans.iter().any(|plan| !plan.nonmembers.is_empty()))
    {
        return Err(WorkerError::Data(
            "native endpoint certification requires one free-family component without pinned realizations"
                .to_owned(),
        ));
    }
    let force = force || config.native_endpoint.is_some();
    let mut outcomes = Vec::new();
    let mut touched: Vec<TouchedEpoch> = Vec::new();
    for (index, component) in components.into_iter().enumerate() {
        // Observations bound the post-fit acknowledgement to the generations the
        // fit examined; arrivals during fitting stay pending for a successor.
        let mut observed: BTreeMap<LookId, ObservedPlan> = BTreeMap::new();
        for plan in &component {
            observed.insert(plan.family_id.clone(), observe_plan(db_pool, plan).await?);
        }
        let free: Vec<&FamilyPlan> = component
            .iter()
            .copied()
            .filter(|plan| !plan.members.is_empty())
            .collect();
        if free.len() > 1 {
            match fit_component(
                db_pool,
                config,
                ownership,
                &free,
                force,
                snapshot_version,
                &snapshot_root,
            )
            .instrument(tracing::info_span!("fit_component", index))
            .await
            {
                Ok((mut result, mut epochs)) => {
                    outcomes.append(&mut result);
                    touched.append(&mut epochs);
                }
                Err(error) => {
                    if config.native_endpoint.is_some() {
                        return Err(error);
                    }
                    for plan in &free {
                        tracing::warn!(family = %plan.family, %error, "component fit failed");
                        for member in &plan.members {
                            outcomes.push((
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::Unavailable(error.to_string()),
                            ));
                        }
                    }
                }
            }
        } else {
            for plan in &free {
                match fit_free(
                    db_pool,
                    config,
                    ownership,
                    plan,
                    force,
                    snapshot_version,
                    &snapshot_root,
                )
                .instrument(tracing::info_span!("fit_family", family = %plan.family))
                .await
                {
                    Ok((mut result, mut epochs)) => {
                        outcomes.append(&mut result);
                        touched.append(&mut epochs);
                    }
                    Err(error) => {
                        tracing::warn!(family = %plan.family, %error, "family fit failed");
                        for member in &plan.members {
                            outcomes.push((
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::Unavailable(error.to_string()),
                            ));
                        }
                    }
                }
            }
        }
        discard_unselected_reservations(db_pool, &component).await?;
        for plan in &component {
            let Some(observed) = observed.get(&plan.family_id) else {
                continue;
            };
            if plan.members.is_empty() && plan.nonmembers.is_empty() {
                for reason in &plan.missing {
                    tracing::warn!(family = %plan.family, %reason, "model fit has no evidence");
                }
                continue;
            }
            for reason in &plan.missing {
                if let Some(member) = plan.members.first().or_else(|| plan.nonmembers.first()) {
                    outcomes.push((
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(reason.clone()),
                    ));
                }
            }
            ack_observed_plan(db_pool, plan, observed, now_unix()).await?;
            if plan.nonmembers.is_empty() {
                continue;
            }
            let head = {
                let mut conn = db_pool.acquire().await?;
                model_store::family_head(&mut conn, &plan.family_id).await?
            };
            for member in &plan.nonmembers {
                match fit_pinned(
                    db_pool,
                    config,
                    ownership,
                    plan,
                    head.as_ref().map(|head| &head.target),
                    member,
                    snapshot_version,
                    &snapshot_root,
                )
                .instrument(tracing::info_span!(
                    "fit_pinned",
                    family = %plan.family,
                    body = %member.body
                ))
                .await
                {
                    Ok((outcome, mut epochs)) => {
                        if outcome != RefitOutcome::Skipped {
                            outcomes.push((member.body.clone(), plan.family.clone(), outcome));
                        }
                        touched.append(&mut epochs);
                    }
                    Err(error) => {
                        tracing::warn!(
                            family = %plan.family,
                            body = %member.body,
                            %error,
                            "pinned realization fit failed"
                        );
                        outcomes.push((
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Unavailable(error.to_string()),
                        ));
                    }
                }
            }
        }
    }
    ack_unplanned_pending(
        db_pool,
        &pending,
        &plans,
        bodies,
        only_looks.as_ref(),
        now_unix(),
    )
    .await?;
    register_bundles(db_pool, config, ownership, &touched).await?;
    Ok(outcomes)
}

fn group_components(plans: &[FamilyPlan]) -> Vec<Vec<&FamilyPlan>> {
    let mut by_body: BTreeMap<UploadBodyId, Vec<usize>> = BTreeMap::new();
    for (index, plan) in plans.iter().enumerate() {
        for member in &plan.members {
            by_body.entry(member.body.clone()).or_default().push(index);
        }
    }
    let mut visited = vec![false; plans.len()];
    let mut components = Vec::new();
    for start in 0..plans.len() {
        if visited[start] {
            continue;
        }
        let mut queue = vec![start];
        let mut component = Vec::new();
        visited[start] = true;
        while let Some(index) = queue.pop() {
            component.push(&plans[index]);
            for member in &plans[index].members {
                for next in by_body.get(&member.body).into_iter().flatten() {
                    let same_qualification = match (plans[index].kind, plans[*next].kind) {
                        (PlanKind::Qualified, PlanKind::Qualified) => true,
                        (PlanKind::Qualified, _) | (_, PlanKind::Qualified) => false,
                        _ => true,
                    };
                    if same_qualification && !visited[*next] {
                        visited[*next] = true;
                        queue.push(*next);
                    }
                }
            }
        }
        components.push(component);
    }
    components
}

async fn discard_unselected_reservations(
    db_pool: &SqlitePool,
    plans: &[&FamilyPlan],
) -> Result<()> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    for plan in plans {
        let subject = SubjectKey::for_family(&plan.family_id);
        let Some(reserved) = model_store::reserved_version(&mut tx, &subject).await? else {
            continue;
        };
        if reserved.kind != model_store::ReservedVersionKind::Family {
            continue;
        }
        let Some(version) = TargetVersion::new(reserved.version) else {
            continue;
        };
        model_store::discard_reserved_family_version(&mut tx, &plan.family_id, version).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn discover(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[UploadBodyId],
) -> Result<Vec<FamilyPlan>> {
    let mut conn = db_pool.acquire().await?;
    let heads = model_store::family_heads(&mut conn).await?;
    let subjects = model_store::subjects(&mut conn).await?;
    drop(conn);

    let mut head_by_family: BTreeMap<LookId, FamilyHead> = BTreeMap::new();
    for head in heads {
        head_by_family.insert(head.target.family.clone(), head);
    }
    let mut families: BTreeSet<LookSlug> = head_by_family
        .keys()
        .filter_map(|family| LookSlug::new(family.as_str()).ok())
        .collect();

    let data = crate::body::published_data_dir(db_pool, config).await?;
    for contribution in db::all_contributions(db_pool).await? {
        let resources = match data.load(&contribution.body) {
            Ok(resources) => resources,
            Err(error) => {
                tracing::warn!(body = %contribution.body, %error, "skipping body resources");
                continue;
            }
        };
        if let Some((_, family)) = crate::pool::realization_scope(&resources, &contribution)? {
            families.insert(family);
        }
    }

    let mut registered: BTreeMap<LookSlug, BTreeSet<(UploadBodyId, BodyRealizationId)>> =
        BTreeMap::new();
    for subject in &subjects {
        let ModelSubject::BodyRealization { realization } = subject else {
            continue;
        };
        let resources = match data.load(&realization.body) {
            Ok(resources) => resources,
            Err(error) => {
                tracing::warn!(body = %realization.body, %error, "skipping registered scope");
                continue;
            }
        };
        let Some(epoch) = resources
            .schema
            .epochs
            .iter()
            .find(|epoch| epoch.id == realization.epoch.get())
        else {
            continue;
        };
        let Some(native) = epoch.native_sim(&realization.native_sim) else {
            continue;
        };
        let Ok(family) = LookSlug::new(native.look.as_str()) else {
            continue;
        };
        families.insert(family.clone());
        registered
            .entry(family)
            .or_default()
            .insert((realization.body.clone(), realization.clone()));
    }

    let mut plans = Vec::new();
    for family in families {
        let Ok(family_id) = LookId::new(family.as_str()) else {
            continue;
        };
        let head = head_by_family.get(&family_id).cloned();
        let mut evidence_scopes: BTreeSet<(UploadBodyId, BodyRealizationId)> = BTreeSet::new();
        for scope in crate::pool::family_realizations(db_pool, config, &family).await? {
            evidence_scopes.insert(scope);
        }
        if let Some(scopes) = registered.get(&family) {
            evidence_scopes.extend(scopes.iter().cloned());
        }
        let evidence: Vec<(UploadBodyId, BodyRealizationId)> =
            evidence_scopes.into_iter().collect();
        if evidence.is_empty() {
            continue;
        }
        if !bodies.is_empty() && !evidence.iter().any(|(body, _)| bodies.contains(body)) {
            continue;
        }

        let mut plan = FamilyPlan {
            family: family.clone(),
            family_id: family_id.clone(),
            head: head.clone(),
            kind: PlanKind::Seed,
            members: Vec::new(),
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        match &head {
            None => {
                plan.kind = PlanKind::Seed;
                for (body, realization) in &evidence {
                    plan.members.push(ScopeMember {
                        body: body.clone(),
                        realization: realization.clone(),
                        scope: EvidenceScope::Seed,
                        admission: None,
                    });
                }
            }
            Some(head) => {
                let mut conn = db_pool.acquire().await?;
                let seed_cohort =
                    model_store::family_cohort(&mut conn, &family_id, CohortRole::Seed).await?;
                let admitted_cohort =
                    model_store::family_cohort(&mut conn, &family_id, CohortRole::Admitted).await?;
                drop(conn);
                let seed_bodies: BTreeSet<UploadBodyId> = seed_cohort
                    .members
                    .iter()
                    .filter_map(|member| match member {
                        CohortMember::Seed { body } => Some(body.clone()),
                        CohortMember::Admitted { .. } => None,
                    })
                    .collect();
                let admitted_usable = matches!(&admitted_cohort.state, FamilyCohortState::Current)
                    && admitted_cohort
                        .members
                        .iter()
                        .any(|member| matches!(member, CohortMember::Admitted { .. }));
                let mut member_keys: BTreeSet<(UploadBodyId, BodyRealizationId)> = BTreeSet::new();
                if admitted_usable {
                    plan.kind = PlanKind::Qualified;
                    plan.cohort_report = admitted_cohort.report;
                    let mut conn = db_pool.acquire().await?;
                    for member in &admitted_cohort.members {
                        let CohortMember::Admitted {
                            realization: version,
                            report: report_id,
                            scope,
                            supported_mask,
                        } = member
                        else {
                            continue;
                        };
                        let realization = &version.realization;
                        let body = realization.body.clone();
                        let Some(stored) = model_store::report(&mut conn, report_id).await? else {
                            plan.missing.push(format!(
                                "admitted report {report_id} for {} is missing",
                                family
                            ));
                            continue;
                        };
                        let candidate_matches = matches!(
                            &stored.report.candidate,
                            ModelVersionId::BodyRealization { realization: candidate }
                                if candidate == version
                        );
                        let scope_covered = scope
                            .points
                            .iter()
                            .all(|point| stored.report.scope.points.contains(point))
                            && stored.report.scope.output_encoding == scope.output_encoding
                            && scope
                                .assessed_bodies
                                .iter()
                                .all(|body| stored.report.scope.assessed_bodies.contains(body));
                        let mask_covered = supported_mask
                            .iter()
                            .all(|cell| stored.report.supported_mask.contains(cell));
                        if !scope_covered
                            || !mask_covered
                            || !candidate_matches
                            || !matches!(stored.report.outcome, AssessmentOutcome::Pass)
                            || !model_store::report_applicable(&mut conn, report_id).await?
                        {
                            plan.missing.push(format!(
                                "admitted report {report_id} for {} does not cover its admitted scope and mask",
                                family
                            ));
                            continue;
                        }
                        let Some(pinned) =
                            pinned_modes_for_candidate(&mut conn, config, &stored.report.candidate)
                                .await?
                        else {
                            plan.missing.push(format!(
                                "admitted report {report_id} for {} has no recoverable physical pins",
                                family
                            ));
                            continue;
                        };
                        member_keys.insert((body.clone(), realization.clone()));
                        let binding = AdmissionBinding {
                            candidate: ModelVersionId::BodyRealization {
                                realization: version.clone(),
                            },
                        };
                        let qualified_scope = EvidenceScope::Qualified {
                            report: scope.as_ref().clone(),
                            mask: supported_mask.clone(),
                            pinned: pinned.clone(),
                        };
                        plan.members.push(ScopeMember {
                            body: body.clone(),
                            realization: realization.clone(),
                            scope: qualified_scope,
                            admission: Some(binding),
                        });
                    }
                    drop(conn);
                }
                if admitted_usable && !plan.members.is_empty() {
                    if seed_bodies.is_empty() {
                        plan.missing.push(format!(
                            "the source-limited seed cohort of {} has no recorded members",
                            family
                        ));
                    }
                    for (body, realization) in &evidence {
                        if member_keys.contains(&(body.clone(), realization.clone()))
                            || !seed_bodies.contains(body)
                        {
                            continue;
                        }
                        plan.members.push(ScopeMember {
                            body: body.clone(),
                            realization: realization.clone(),
                            scope: EvidenceScope::Seed,
                            admission: None,
                        });
                        member_keys.insert((body.clone(), realization.clone()));
                    }
                    for (body, realization) in &evidence {
                        if !member_keys.contains(&(body.clone(), realization.clone())) {
                            plan.nonmembers.push(ScopeMember {
                                body: body.clone(),
                                realization: realization.clone(),
                                scope: EvidenceScope::Experimental,
                                admission: None,
                            });
                        }
                    }
                } else {
                    plan.kind = PlanKind::SeedAdvance;
                    plan.cohort_report = None;
                    plan.members.clear();
                    plan.nonmembers.clear();
                    match &admitted_cohort.state {
                        FamilyCohortState::Empty if head.source_limited => {}
                        FamilyCohortState::Empty => plan.missing.push(format!(
                            "{} has no admitted cohort; refitting the source-limited seed cohort",
                            family
                        )),
                        FamilyCohortState::Inapplicable { reason, .. } => plan.missing.push(format!(
                            "the admitted cohort of {} is not applicable ({reason:?}); refitting the source-limited seed cohort",
                            family
                        )),
                        FamilyCohortState::Current => plan.missing.push(format!(
                            "the admitted cohort of {} has no applicable exact report domain; refitting the source-limited seed cohort",
                            family
                        )),
                    }
                    if seed_bodies.is_empty() {
                        plan.missing.push(format!(
                            "the source-limited seed cohort of {} has no recorded members; no body joins it without an explicit admission",
                            family
                        ));
                    }
                    for (body, realization) in &evidence {
                        if seed_bodies.contains(body) {
                            plan.members.push(ScopeMember {
                                body: body.clone(),
                                realization: realization.clone(),
                                scope: EvidenceScope::Seed,
                                admission: None,
                            });
                        } else {
                            plan.nonmembers.push(ScopeMember {
                                body: body.clone(),
                                realization: realization.clone(),
                                scope: EvidenceScope::Experimental,
                                admission: None,
                            });
                        }
                    }
                    if plan.members.is_empty() && !seed_bodies.is_empty() {
                        plan.missing.push(format!(
                            "the source-limited seed cohort of {} has no eligible evidence",
                            family
                        ));
                    }
                }
            }
        }
        if plan.members.is_empty() && plan.nonmembers.is_empty() && plan.missing.is_empty() {
            plan.missing
                .push(format!("no eligible evidence for family {family}"));
        }
        plans.push(plan);
    }
    let now = now_unix();
    let mut conn = db_pool.acquire().await?;
    for plan in &plans {
        model_store::register_subject(
            &mut conn,
            &ModelSubject::SharedFamily {
                family: plan.family_id.clone(),
            },
            now,
        )
        .await?;
        for member in plan.members.iter().chain(plan.nonmembers.iter()) {
            model_store::register_subject(
                &mut conn,
                &ModelSubject::BodyRealization {
                    realization: member.realization.clone(),
                },
                now,
            )
            .await?;
        }
    }
    Ok(plans)
}

async fn fit_free(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    force: bool,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(
    Vec<(UploadBodyId, LookSlug, RefitOutcome)>,
    Vec<TouchedEpoch>,
)> {
    let server_job = ownership.server_id();
    let sources = source_identity::sources().storage();
    let subject = SubjectKey::for_family(&plan.family_id);
    let observed = observe_plan(db_pool, plan).await?;
    let observed_pending = observed.family;
    let observed_anchor = {
        let mut conn = db_pool.acquire().await?;
        model_store::subject_state(&mut conn, &subject)
            .await?
            .and_then(|state| state.anchor_revision)
    };

    let mut member_pools: Vec<(ScopeMember, LookPool)> = Vec::new();
    for member in &plan.members {
        let transforms = TransformDir::new(&config.transforms);
        if transforms.load_optional(&member.body)?.is_none() {
            ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
            return Ok((
                vec![(
                    member.body.clone(),
                    plan.family.clone(),
                    RefitOutcome::Unavailable(format!(
                        "no input transform is published for {}",
                        member.body
                    )),
                )],
                Vec::new(),
            ));
        }
        let pool = crate::pool::build(
            db_pool,
            config,
            &member.body,
            &plan.family,
            &member.realization,
            &member.scope,
        )
        .await?;
        if !pool.images.is_empty() {
            member_pools.push((member.clone(), pool));
        }
    }
    if member_pools.is_empty() {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(
                            "no eligible evidence enters the family fit".to_owned(),
                        ),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }

    crate::pool::resolve_contributors(member_pools.iter_mut().map(|(_, pool)| pool))?;
    let capture_groups = native_group_count(member_pools.iter().map(|(_, pool)| pool))?;
    {
        let mut conn = db_pool.acquire().await?;
        let names = body_display_names(snapshot_root, &plan.members);
        note_missing_capture_groups(
            &mut conn,
            &plan.family_id,
            &plan.members,
            &names,
            capture_groups,
            now_unix(),
        )
        .await?;
    }
    if capture_groups == 0 {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(
                            "no eligible native images remain after excluding unsupported settings"
                                .to_owned(),
                        ),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }
    if capture_groups < 2 && plan.kind == PlanKind::Qualified {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(
                            "missing independent capture groups for a held-out family fold"
                                .to_owned(),
                        ),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }

    if admitted_scoring_pending(
        db_pool,
        member_pools.iter().map(|(member, pool)| (member, pool)),
    )
    .await?
    {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            component_unavailable(&[plan], QUALIFIED_SCORING_PENDING),
            Vec::new(),
        ));
    }
    let mut observed_evidence = crate::pool::EvidenceObservation::merge(
        member_pools.iter().map(|(_, pool)| &pool.observation),
    )?;
    let scores = load_consistency_scores(db_pool, &member_pools).await?;
    let mut training_pools: Vec<LookPool> = Vec::new();
    let mut partitions: BTreeMap<(UploadBodyId, BodyRealizationId), Partition> = BTreeMap::new();
    for (member, pool) in &member_pools {
        let partition = partition_pool(pool, &subject)?;
        training_pools.push(training_pool(pool, &partition)?);
        partitions.insert((member.body.clone(), member.realization.clone()), partition);
    }
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let roots = roots::load_family(&training_pools, &scores)?;
    let weighted = weights::weigh_family(&training_pools, &params, &roots.weights, &scores)?;
    let contributors = weights::family_contributor_index(&training_pools, &scores);
    let projection_pools: Vec<LookPool> = member_pools
        .iter()
        .map(|(_, pool)| native_only(pool))
        .collect();
    let options = fit_options(config);
    let weighting = weighting_dependencies(plan, &member_pools);
    let prefit_native = prefit_body_dependencies(
        config,
        &[plan],
        &member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Native,
    )?;
    let prefit_published = prefit_body_dependencies(
        config,
        &[plan],
        &member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Published,
    )?;
    let target_deps = target_dependencies(
        config,
        plan,
        &member_pools,
        &roots,
        snapshot_version,
        &options,
        &partitions,
        BodyStateStage::Native,
    )?;
    let mut split_deps = {
        let mut dependencies = target_deps.clone();
        dependencies.extend(crate::pool::stage_dependencies(
            &projection_pools,
            crate::pool::EvidenceStage::Native,
        ));
        dependencies.sort();
        dependencies.dedup();
        dependencies
    };
    let mut all = weighting.clone();
    all.extend(prefit_native.iter().cloned());
    all.extend(prefit_published.iter().cloned());
    all.extend(target_deps.iter().cloned());
    all.extend(split_deps.iter().cloned());
    crate::pool::complete_observation(db_pool, &mut observed_evidence, &all).await?;
    let prefit_native_snapshot = observed_evidence.snapshot_for(&prefit_native)?;
    let prefit_published_snapshot = observed_evidence.snapshot_for(&prefit_published)?;
    let target_snapshot = observed_evidence.snapshot_for(&target_deps)?;
    let mut split_snapshot = observed_evidence.snapshot_for(&split_deps)?;
    let participating: BTreeSet<(UploadBodyId, BodyRealizationId)> = member_pools
        .iter()
        .filter(|(_, pool)| !weighted.body_entries_native(pool).is_empty())
        .map(|(member, _)| (member.body.clone(), member.realization.clone()))
        .collect();
    let mut lineage = load_lineage(db_pool, config, &member_pools, &participating).await?;
    if !lineage.authoritative_missing.is_empty() {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(
                            "admitted lineage state is not recoverable".to_owned(),
                        ),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }

    let previous = match &plan.head {
        Some(head) => {
            Some(load_target_snapshot(db_pool, config, &plan.family, head.target.version).await?)
        }
        None => None,
    };
    if let Some(snapshot) = &previous
        && relative_gauge(&snapshot.record).is_none()
    {
        let target = plan
            .head
            .as_ref()
            .expect("a previous release implies a head")
            .target
            .clone();
        return migration_outcome(db_pool, plan, &target, snapshot.record.version).await;
    }

    let mut target = current_fit_target(plan);
    let family_data = free_family(
        target.clone(),
        previous.as_ref().map(|snapshot| &snapshot.record),
    );
    let targets: BTreeMap<BodyRealizationId, FamilyTargetId> = member_pools
        .iter()
        .map(|(member, _)| (member.realization.clone(), target.clone()))
        .collect();
    let mut prepared_modes = body_modes_for_members(&member_pools)?;
    rebind_lineage_modes(&mut lineage, &mut prepared_modes)?;
    let BuiltBodies {
        bodies: bodies_data,
        modes: mut body_modes,
        admitted,
        control: control_evidence,
    } = build_bodies(
        &member_pools,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &prepared_modes,
        true,
    )?;
    drop(weighted);
    drop(contributors);
    if bodies_data.is_empty() {
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable(
                            "no native evidence with an observed WB mode enters the family fit"
                                .to_owned(),
                        ),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }
    let designation =
        component_designation(db_pool, bodies_data.iter().map(|body| &body.id)).await?;
    let reanchor = reanchor_pending(designation.as_ref(), previous.as_ref());
    let shift = match &designation {
        Some(designation) => {
            apply_designation(
                db_pool,
                config,
                designation,
                &mut lineage,
                &bodies_data,
                &mut body_modes,
            )
            .await?
        }
        None => None,
    };
    let fingerprint = standalone_family_fingerprint(
        plan,
        &member_pools,
        &training_pools,
        &roots,
        &scores,
        &options,
    )?;
    drop(training_pools);
    let prior_attempt = {
        let mut conn = db_pool.acquire().await?;
        model_store::fit_attempt(&mut conn, &subject).await?
    };
    if !force && !reanchor && prior_attempt.is_none() && {
        let mut conn = db_pool.acquire().await?;
        pool_fingerprint_matches(
            model_store::pool_fingerprint(&mut conn, &subject)
                .await?
                .as_deref(),
            &fingerprint,
        )
    } {
        let touched = diagnose_members(
            db_pool,
            config,
            ownership,
            plan,
            snapshot_version,
            snapshot_root,
        )
        .await?;
        return Ok((Vec::new(), touched));
    }
    let mut resume_inventories = BTreeMap::new();
    let mut resume = prior_attempt
        .as_ref()
        .and_then(|attempt| attempt.states.get(FAMILY_BLOCK))
        .and_then(|checkpoint| {
            serde_json::from_str::<StoredCheckpoint>(checkpoint.as_str())
                .ok()
                .map(|checkpoint| {
                    resume_inventories = checkpoint.inventories;
                    checkpoint.state
                })
        })
        .filter(|state| state.generation.resumable());
    if let Some(state) = &mut resume
        && (rebind_hier_state(state, &resume_inventories, &mut prepared_modes).is_err()
            || shift.is_some()
                && !lineage
                    .gauge
                    .as_ref()
                    .is_some_and(|saved| resumes_in_gauge(state, &saved.gauge)))
    {
        resume = None;
    }
    let mut hier_options = hier_options(config, &lineage, &bodies_data, resume, BodyPin::Free);
    let mut input = HierInput {
        families: vec![family_data],
        bodies: bodies_data,
    };
    let native_evidence = component_native_evidence(&[plan], &member_pools, &scores, &options)?;
    let fingerprints = BTreeMap::from([(plan.family_id.clone(), fingerprint.clone())]);
    if !force
        && !reanchor
        && let Some(refresh) = fit_recipe_refresh(
            db_pool,
            &mut input,
            &mut hier_options,
            native_evidence,
            &[plan],
            &fingerprints,
        )
        .await?
    {
        let refreshed = publish_component_recipe_refresh(
            db_pool,
            config,
            ownership,
            &[plan],
            &BTreeMap::from([(plan.family_id.clone(), observed)]),
            &member_pools,
            &partitions,
            &scores,
            &refresh,
            &body_modes,
            &control_evidence,
            &fingerprints,
            &mut observed_evidence,
            snapshot_version,
            snapshot_root,
        )
        .await?;
        return Ok(refreshed);
    }
    target = reserve_fit_targets(db_pool, &[plan], &mut input, now_unix())
        .await?
        .remove(&plan.family)
        .expect("every plan has a target");
    let native_key = component_native_key(&input, &mut hier_options, native_evidence);
    let native_support = capture_previous_support(&input);
    log_fit_input(&input);
    let fit = fit_with_checkpoint(&input, &mut hier_options, fit_hierarchical);
    drop(input);
    let mut fit = match fit {
        Ok(fit) => fit,
        Err(looklab_fit::FitError::NoImages) => {
            ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
            return Ok((
                plan.members
                    .iter()
                    .map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Unavailable(
                                "no native images remain after partition and eligibility"
                                    .to_owned(),
                            ),
                        )
                    })
                    .collect(),
                Vec::new(),
            ));
        }
        Err(looklab_fit::FitError::NoModelErrorEvidence) => {
            let mut conn = db_pool.acquire().await?;
            model_store::record_pool_fingerprint(&mut conn, &subject, &fingerprint, now_unix())
                .await?;
            drop(conn);
            ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
            return Ok((
                plan.members
                    .iter()
                    .map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Unavailable(
                                "missing independent capture groups for held-out model error"
                                    .to_owned(),
                            ),
                        )
                    })
                    .collect(),
                Vec::new(),
            ));
        }
        Err(error) => return Err(WorkerError::Fit(error)),
    };
    hier_options.resume = None;
    log_fit_result(&fit.diagnostics, fit.numerically_publishable());
    let now = now_unix();
    if !fit.numerically_publishable() {
        let state = serde_json::to_string(&StoredCheckpoint {
            state: fit.state.clone(),
            inventories: body_modes.clone(),
        })?;
        let diagnostics = serde_json::json!({
            "converged": fit.diagnostics.converged,
            "evaluations": fit.diagnostics.evaluations,
            "outer_iterations": fit.diagnostics.outer_iterations,
            "limitations": fit.diagnostics.limitations,
        })
        .to_string();
        let first_attempt = prior_attempt
            .as_ref()
            .map_or(now, |attempt| attempt.started_at);
        let mut tx = model_store::begin_immediate(db_pool).await?;
        let consecutive = model_store::record_fit_attempt(
            &mut tx,
            &subject,
            FAMILY_BLOCK,
            Some(&FitCheckpoint::new(state)),
            now,
        )
        .await?;
        if consecutive >= config.max_consecutive_nonconverged {
            model_store::open_fit_hold(
                &mut tx,
                &subject,
                consecutive,
                first_attempt,
                now,
                &diagnostics,
            )
            .await?;
        }
        tx.commit().await?;
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::NotConverged(target.version.get()),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }
    {
        let mut conn = db_pool.acquire().await?;
        model_store::clear_fit_attempt(&mut conn, &subject).await?;
        model_store::resolve_fit_hold(&mut conn, &subject).await?;
    }

    if capture_groups < 2
        && let Some(family) = fit
            .families
            .iter_mut()
            .find(|family| family.target.family == plan.family_id)
    {
        clear_family_support(family);
    }
    let family = fit
        .family_of(&plan.family_id)
        .ok_or_else(|| WorkerError::Data("the hierarchical fit produced no family".to_owned()))?;
    let gauge = fit
        .components
        .iter()
        .find(|gauge| {
            plan.members
                .iter()
                .any(|member| member.body.as_str() == gauge.designated.as_str())
        })
        .cloned();
    let gauge_value = gauge
        .as_ref()
        .map_or(0.0, |gauge| gauge_value(&fit.bodies, gauge));
    let candidate = candidate_estimates(&family.look, &family.probes, family.output_space);
    let candidate_probes = stored_probes(&family.look, &family.probes);
    let (gate, anchor_id, published_gated, gauge_use) = match (&designation, &previous) {
        (Some(designation), Some(snapshot)) if reanchor => {
            let (gate, published_gated, gauge_use) = reanchor_release(
                &params,
                designation,
                shift.as_ref(),
                snapshot,
                &candidate,
                roots.observations.clone(),
                gauge_value,
            )?;
            (gate, target.version.get(), published_gated, Some(gauge_use))
        }
        _ => {
            let anchor_version = select_anchor(db_pool, &plan.family, target.version).await?;
            let anchor = match anchor_version {
                Some(version) => Some(
                    load_target_snapshot(
                        db_pool,
                        config,
                        &plan.family,
                        TargetVersion::new(version).ok_or_else(|| {
                            WorkerError::Data("anchor target version is zero".to_owned())
                        })?,
                    )
                    .await?,
                ),
                None => None,
            };
            if let Some(snapshot) = &anchor
                && relative_gauge(&snapshot.record).is_none()
            {
                return migration_outcome(db_pool, plan, &target, snapshot.record.version).await;
            }
            let previous_probes = match &previous {
                Some(snapshot) => stored_estimates(&snapshot.look, &snapshot.record, gauge_value)?,
                None => candidate.clone(),
            };
            let anchor_probes = match &anchor {
                Some(snapshot) => stored_estimates(&snapshot.look, &snapshot.record, gauge_value)?,
                None => previous_probes.clone(),
            };
            let anchor_id = anchor_version.unwrap_or(target.version.get());
            let gated = gated_since_anchor(previous.as_ref(), anchor_id, &anchor_probes);
            let mut published_gated = if anchor_id == target.version.get() {
                GatedUnion::at_anchor(&candidate)
            } else {
                gated.clone()
            };
            published_gated.include(&candidate);
            let gate = gate_release(
                &params,
                &GateInput {
                    candidate: candidate.clone(),
                    previous: previous_probes,
                    anchor: anchor_probes,
                    root_observations: roots.observations.clone(),
                    gated_since_anchor: gated,
                },
            );
            let gauge_use = designation.as_ref().map(|designation| GaugeDesignationUse {
                designation: designation.id,
                reanchor: None,
            });
            (gate, anchor_id, published_gated, gauge_use)
        }
    };
    tracing::info!(
        family = %plan.family,
        version = target.version.get(),
        passed = gate.passed,
        reanchor = gate.kind == GateKind::ReAnchor,
        "release gate"
    );
    if !gate.passed {
        db::insert_gate_failure(
            db_pool,
            plan.family.as_str(),
            target.version.get(),
            &gate_failure_json(&gate, gauge_use.as_ref())?,
            now,
        )
        .await?;
        let mut conn = db_pool.acquire().await?;
        model_store::record_pool_fingerprint(&mut conn, &subject, &fingerprint, now).await?;
        drop(conn);
        ack_observed_plan(db_pool, plan, &observed, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Held(target.version.get()),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }

    let summary = provenance_summary(
        family,
        &member_pools,
        anchor_id,
        &roots,
        snapshot_version,
        now,
    )?;
    let document_provenance = embedded_provenance(family, &summary);
    let maker = member_pools.first().map_or_else(
        || plan.family.as_str().to_owned(),
        |(_, pool)| pool.body.make().to_owned(),
    );
    let (document, document_bytes) = look_document(
        &plan.family,
        target.version.get(),
        family,
        &maker,
        &document_provenance,
    )?;
    let release = ReleaseRecord {
        version: target.version.get(),
        gauge: gauge_value,
        gauge_convention: GaugeConvention::Relative,
        anchor: anchor_id,
        clip_k: family.clip_k,
        output_space: family.output_space,
        probes: candidate_probes,
        gated_since_anchor: published_gated,
        converged: fit.diagnostics.converged,
        gate: Some(gate.clone()),
        approximation_p95: None,
        target: ReleaseTarget::Fitted,
        held_out_refit: HeldOutRefit::of(family.held_out),
        gauge_designation: gauge_use,
        provenance: summary.clone(),
        created_at: now,
    };
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let facts = release_facts(&admitted, &plan.members);
    let diagnostics = prepare_member_diagnostics(
        db_pool,
        config,
        plan,
        &target,
        &member_pools,
        &fit,
        snapshot_version,
        now,
    )
    .await?;
    let mut touched = Vec::new();
    let mut candidates: Vec<(ModelSubject, ModelVersionId)> = Vec::new();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let published = publish_target(
        &mut tx,
        config,
        plan,
        &target,
        &document,
        &document_bytes,
        &release,
        &facts,
        &roots,
        &target_deps,
        &target_snapshot,
        observed_anchor,
        &lease(ownership, &server_job),
        observed_pending,
        safety,
        now,
    )
    .await?;
    let family_dependency = DependencyRef::required(
        DependencyKind::FamilyVersion,
        DependencyTarget::family_version(&target),
    );
    let accepted_target = model_store::observe_dependency_snapshot(
        &mut tx,
        std::slice::from_ref(&family_dependency),
        now,
    )
    .await?;
    if !split_deps.contains(&family_dependency) {
        split_deps.push(family_dependency.clone());
    }
    split_snapshot.retain(|entry| entry.dependency != family_dependency);
    split_snapshot.extend(accepted_target);
    let look_artifacts: Vec<ArtifactBinding> = published
        .artifacts
        .iter()
        .filter(|artifact| artifact.role == ArtifactRole::Look)
        .copied()
        .collect();
    let body_versions = persist_body_states(
        &mut tx,
        config,
        plan,
        &fit,
        &body_modes,
        gauge.as_ref(),
        gauge_value,
        snapshot_version,
        &prefit_native,
        &prefit_native_snapshot,
        &prefit_published,
        &prefit_published_snapshot,
        &options,
        now,
    )
    .await?;
    for (member, pool) in &member_pools {
        let partition = partitions
            .get(&(member.body.clone(), member.realization.clone()))
            .expect("every member has a partition");
        let membership = membership(pool, partition)?;
        let (native_version, recipe_version) = persist_realization(
            &mut tx,
            config,
            &target,
            member,
            &control_evidence
                .get(&member.realization)
                .cloned()
                .unwrap_or_default(),
            &fit,
            &body_versions,
            &look_artifacts,
            &membership,
            &target_deps,
            &prefit_native,
            &prefit_published,
            safety,
            now,
        )
        .await?;
        if let Some(version) = recipe_version {
            if let Some(published) = body_versions.get(&member.body) {
                touched.push(TouchedEpoch {
                    body: member.body.clone(),
                    epoch: member.realization.epoch.get(),
                    snapshot_version,
                    snapshot_root: snapshot_root.to_owned(),
                    published_state_version: published.published,
                });
            }
            let candidate = ModelVersionId::BodyRealization {
                realization: looklab_schema::BodyRealizationVersionId {
                    realization: member.realization.clone(),
                    version,
                    target: target.clone(),
                },
            };
            let subject = ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            };
            if safety.accepted() {
                schedule_candidate(&mut tx, &subject, &candidate, now).await?;
                candidates.push((subject, candidate));
            }
        }
        if let Some(version) = native_version {
            let candidate = ModelVersionId::BodyRealization {
                realization: looklab_schema::BodyRealizationVersionId {
                    realization: member.realization.clone(),
                    version,
                    target: target.clone(),
                },
            };
            let subject = ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            };
            if safety.accepted() {
                schedule_candidate(&mut tx, &subject, &candidate, now).await?;
                candidates.push((subject, candidate));
            }
        }
    }
    let family_subject = ModelSubject::SharedFamily {
        family: plan.family_id.clone(),
    };
    let family_candidate = ModelVersionId::SharedFamily {
        target: target.clone(),
    };
    if safety.accepted() {
        schedule_candidate(&mut tx, &family_subject, &family_candidate, now).await?;
        candidates.push((family_subject, family_candidate));
    }
    record_joint_fingerprint(
        &mut tx,
        &plan.family_id,
        &fingerprint,
        fit.native_stage.as_ref().map(|_| &native_key),
        &native_support,
        now,
    )
    .await?;
    record_native_stage(&mut tx, &native_key, &[plan], &fit, now).await?;
    for diagnostic in diagnostics {
        let body_state = body_versions[&diagnostic.record.subject.body].published;
        persist_diagnostic(&mut tx, config, diagnostic, body_state, now).await?;
    }
    tx.commit().await?;
    tracing::info!(
        family = %plan.family,
        version = target.version.get(),
        members = plan.members.len(),
        accepted = safety.accepted(),
        "family subject persisted"
    );
    for (subject, candidate) in &candidates {
        if matches!(candidate, ModelVersionId::BodyRealization { .. }) {
            let pending = {
                let mut conn = db_pool.acquire().await?;
                model_store::pending_generation(&mut conn, &subject.key()).await?
            };
            select_experimental(
                db_pool,
                ownership,
                &subject.key(),
                candidate,
                &target,
                pending,
                published.anchor,
                now,
            )
            .await?;
        }
    }
    if let Ok(projection_weighted) =
        weights::weigh_family(&projection_pools, &params, &roots.weights, &scores)
    {
        let projection_contributors = weights::family_contributor_index(&projection_pools, &scores);
        for (member, pool) in &member_pools {
            let Some(body) = fit.state.bodies.iter().find(|body| body.id == member.body) else {
                continue;
            };
            let Some(realization) = fit.state.realizations.iter().find(|realization| {
                realization.id == member.realization && realization.target == target
            }) else {
                continue;
            };
            propose_firmware_split(
                db_pool,
                config,
                ownership,
                pool,
                &target,
                &family.look,
                family.output_space,
                &body.state,
                realization.state.clip_k,
                body_modes.get(&member.body),
                &projection_weighted,
                &projection_contributors,
                &split_deps,
                &split_snapshot,
                &options,
            )
            .await;
        }
    } else {
        tracing::warn!(family = %plan.family, "firmware split weighting failed");
    }
    ack_observed_plan(db_pool, plan, &observed, now).await?;

    if plan.kind == PlanKind::Qualified {
        update_reputation(
            db_pool,
            &plan.family,
            target.version.get(),
            &member_pools,
            previous.as_ref().map(|snapshot| snapshot.record.created_at),
            lease(ownership, &server_job),
            &sources,
            &target_deps,
            &target_snapshot,
        )
        .await?;
    }
    Ok((
        plan.members
            .iter()
            .map(|member| {
                (
                    member.body.clone(),
                    plan.family.clone(),
                    RefitOutcome::Published(target.version.get()),
                )
            })
            .collect(),
        touched,
    ))
}

fn log_fit_input(input: &HierInput) {
    tracing::info!(
        bodies = input.bodies.len(),
        families = input.families.len(),
        images = input
            .bodies
            .iter()
            .flat_map(|body| &body.realizations)
            .map(|realization| realization.images.len())
            .sum::<usize>(),
        "fit input built"
    );
}

fn log_fit_result(diagnostics: &looklab_fit::hierarchical::HierDiagnostics, publishable: bool) {
    tracing::info!(
        converged = diagnostics.converged,
        publishable,
        evaluations = diagnostics.evaluations,
        outer_iterations = diagnostics.outer_iterations,
        limitations = ?diagnostics.limitations,
        "fit result"
    );
}

fn fit_with_checkpoint<T>(
    input: &HierInput,
    options: &mut HierOptions,
    fit: impl Fn(&HierInput, &HierOptions) -> Result<T, looklab_fit::FitError>,
) -> Result<T, looklab_fit::FitError> {
    match fit(input, options) {
        Err(
            error @ (looklab_fit::FitError::ResumeMismatch
            | looklab_fit::FitError::WarmStartOutOfDomain(_)),
        ) if options.resume.is_some() => {
            tracing::warn!(%error, "restarting without the checkpoint");
            options.resume = None;
            fit(input, options)
        }
        result => result,
    }
}

fn free_family(target: FamilyTargetId, previous: Option<&ReleaseRecord>) -> FamilyData {
    FamilyData {
        target,
        mode: FamilyMode::Fit,
        previous_support: previous.map(previous_support),
    }
}

fn current_fit_target(plan: &FamilyPlan) -> FamilyTargetId {
    plan.head.as_ref().map_or_else(
        || FamilyTargetId {
            family: plan.family_id.clone(),
            version: TargetVersion::new(1).expect("one is a positive target version"),
        },
        |head| head.target.clone(),
    )
}

async fn reserve_fit_targets(
    db_pool: &SqlitePool,
    plans: &[&FamilyPlan],
    input: &mut HierInput,
    now: i64,
) -> Result<BTreeMap<LookSlug, FamilyTargetId>> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let mut targets = BTreeMap::new();
    let mut by_family = BTreeMap::new();
    for plan in plans {
        let target = model_store::reserve_family_version(&mut tx, &plan.family_id, now).await?;
        by_family.insert(plan.family_id.clone(), target.clone());
        targets.insert(plan.family.clone(), target);
    }
    tx.commit().await?;
    for family in &mut input.families {
        family.target = by_family[&family.target.family].clone();
    }
    for body in &mut input.bodies {
        for realization in &mut body.realizations {
            realization.target = by_family[&realization.target.family].clone();
        }
    }
    Ok(targets)
}

#[derive(Serialize, Deserialize)]
struct StoredJointFingerprint {
    pool: Sha256Hex,
    native: Sha256Hex,
    support: Option<PreviousSupport>,
}

fn pool_fingerprint_matches(stored: Option<&str>, pool: &str) -> bool {
    stored.is_some_and(|stored| {
        stored == pool
            || serde_json::from_str::<StoredJointFingerprint>(stored)
                .is_ok_and(|stored| stored.pool.to_hex() == pool)
    })
}

fn capture_previous_support(input: &HierInput) -> BTreeMap<LookId, Option<PreviousSupport>> {
    input
        .families
        .iter()
        .map(|family| {
            (
                family.target.family.clone(),
                family.previous_support.clone(),
            )
        })
        .collect()
}

async fn record_joint_fingerprint(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
    pool: &str,
    native: Option<&NativeStageKey>,
    support: &BTreeMap<LookId, Option<PreviousSupport>>,
    now: i64,
) -> Result<()> {
    let Some(native) = native else {
        model_store::record_pool_fingerprint(conn, &SubjectKey::for_family(family), pool, now)
            .await?;
        return Ok(());
    };
    let pool = Sha256Hex::parse(pool).expect("pool fingerprints are SHA-256");
    let fingerprint = StoredJointFingerprint {
        pool,
        native: *native.as_sha256(),
        support: support[family].clone(),
    };
    model_store::record_pool_fingerprint(
        conn,
        &SubjectKey::for_family(family),
        &serde_json::to_string(&fingerprint)?,
        now,
    )
    .await?;
    Ok(())
}

fn component_native_key(
    input: &HierInput,
    options: &mut HierOptions,
    evidence: Sha256Hex,
) -> NativeStageKey {
    let resume = options.resume.take();
    let numerical = native_stage_digest(input, options);
    options.resume = resume;
    let mut hash = Sha256::new();
    hash.update(b"looklab-component-native-stage/1");
    hash.update(source_identity::checkpoint_identity().to_hex().as_bytes());
    hash.update(evidence.to_hex().as_bytes());
    hash.update(numerical.0);
    NativeStageKey::new(Sha256Hex::from_bytes(hash.finalize().into()))
}

struct RecipeRefresh {
    fit: looklab_fit::hierarchical::HierarchicalFit,
    native_key: NativeStageKey,
    support: BTreeMap<LookId, Option<PreviousSupport>>,
    computed_native: bool,
}

async fn fit_recipe_refresh(
    db_pool: &SqlitePool,
    input: &mut HierInput,
    options: &mut HierOptions,
    evidence: Sha256Hex,
    plans: &[&FamilyPlan],
    fingerprints: &BTreeMap<LookId, String>,
) -> Result<Option<RecipeRefresh>> {
    if plans.iter().any(|plan| {
        plan.head
            .as_ref()
            .is_none_or(|head| !head.applicability.is_current())
    }) {
        return Ok(None);
    }
    let mut conn = db_pool.acquire().await?;
    let mut changed = false;
    let mut support = BTreeMap::new();
    let mut previous_keys = Vec::with_capacity(plans.len());
    for plan in plans {
        let stored =
            model_store::pool_fingerprint(&mut conn, &SubjectKey::for_family(&plan.family_id))
                .await?;
        let Some(stored) =
            stored.and_then(|stored| serde_json::from_str::<StoredJointFingerprint>(&stored).ok())
        else {
            return Ok(None);
        };
        previous_keys.push(stored.native);
        changed |= stored.pool.to_hex() != fingerprints[&plan.family_id];
        support.insert(plan.family_id.clone(), stored.support);
    }
    if !changed {
        return Ok(None);
    }
    // Support hysteresis is bound to the release that established this pin.
    let current_support: Vec<_> = input
        .families
        .iter_mut()
        .map(|family| {
            std::mem::replace(
                &mut family.previous_support,
                support[&family.target.family].clone(),
            )
        })
        .collect();
    let native_key = component_native_key(input, options, evidence);
    if previous_keys
        .iter()
        .any(|key| key != native_key.as_sha256())
    {
        for (family, support) in input.families.iter_mut().zip(current_support) {
            family.previous_support = support;
        }
        return Ok(None);
    }
    let memo = model_store::component_native_stage(&mut conn, &native_key)
        .await?
        .and_then(|bytes| NativeStageMemo::from_bytes(&bytes).ok());
    drop(conn);
    let resume = options.resume.take();
    let started = std::time::Instant::now();
    let cached = match &memo {
        Some(memo) => match fit_hierarchical_from_native_stage(input, options, memo) {
            Ok(fit) => Some(fit),
            Err(looklab_fit::FitError::NativeStageMismatch) => None,
            Err(error) => return Err(error.into()),
        },
        None => None,
    };
    let computed_native = cached.is_none();
    let fit = match cached {
        Some(fit) => fit,
        None => fit_hierarchical(input, options)?,
    };
    options.resume = resume;
    tracing::info!(computed_native, elapsed = ?started.elapsed(), "component recipe refresh fitted");
    Ok(Some(RecipeRefresh {
        fit,
        native_key,
        support,
        computed_native,
    }))
}

async fn record_native_stage(
    tx: &mut sqlx::SqliteConnection,
    key: &NativeStageKey,
    plans: &[&FamilyPlan],
    fit: &looklab_fit::hierarchical::HierarchicalFit,
    now: i64,
) -> Result<()> {
    let Some(memo) = &fit.native_stage else {
        return Ok(());
    };
    let families: Vec<_> = plans.iter().map(|plan| plan.family_id.clone()).collect();
    for family in &families {
        if !model_store::family_head(tx, family)
            .await?
            .is_some_and(|head| {
                fit.family_of(family)
                    .is_some_and(|result| result.target == head.target)
            })
        {
            return Ok(());
        }
    }
    model_store::record_component_native_stage(tx, key, &families, &memo.to_bytes(), now).await?;
    Ok(())
}

/// The consistency job releases the hold by noting evidence arrival when it finishes.
const QUALIFIED_SCORING_PENDING: &str = "qualified consistency scoring is pending";

fn component_unavailable(
    plans: &[&FamilyPlan],
    reason: &str,
) -> Vec<(UploadBodyId, LookSlug, RefitOutcome)> {
    plans
        .iter()
        .flat_map(|plan| {
            plan.members.iter().map(|member| {
                (
                    member.body.clone(),
                    plan.family.clone(),
                    RefitOutcome::Unavailable(reason.to_owned()),
                )
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn publish_component_recipe_refresh(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plans: &[&FamilyPlan],
    observed_plans: &BTreeMap<LookId, ObservedPlan>,
    member_pools: &[(ScopeMember, LookPool)],
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    scores: &ConsistencyScores,
    refresh: &RecipeRefresh,
    body_modes: &BTreeMap<UploadBodyId, BodyModes>,
    control_evidence: &BTreeMap<BodyRealizationId, ControlEvidence>,
    fingerprints: &BTreeMap<LookId, String>,
    observed: &mut crate::pool::EvidenceObservation,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(
    Vec<(UploadBodyId, LookSlug, RefitOutcome)>,
    Vec<TouchedEpoch>,
)> {
    let now = now_unix();
    let fit = &refresh.fit;
    let publishable = fit.numerically_publishable();
    log_fit_result(&fit.diagnostics, publishable);
    if !publishable {
        ack_observed_plans(db_pool, plans, observed_plans, now).await?;
        return Ok((
            plans
                .iter()
                .flat_map(|plan| {
                    let version = current_fit_target(plan).version.get();
                    plan.members.iter().map(move |member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::NotConverged(version),
                        )
                    })
                })
                .collect(),
            Vec::new(),
        ));
    }

    let options = fit_options(config);
    let prefit_native = prefit_body_dependencies(
        config,
        plans,
        member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Native,
    )?;
    let prefit_published = prefit_body_dependencies(
        config,
        plans,
        member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Published,
    )?;
    let mut dependencies = prefit_published.clone();
    let mut families = Vec::new();
    for plan in plans {
        let target = current_fit_target(plan);
        let pools: Vec<_> = member_pools
            .iter()
            .filter(|(_, pool)| pool.look == plan.family)
            .cloned()
            .collect();
        let roots = roots::load_family(pools.iter().map(|(_, pool)| pool), scores)?;
        let mut edges = target_dependencies(
            config,
            plan,
            &pools,
            &roots,
            snapshot_version,
            &options,
            partitions,
            BodyStateStage::Native,
        )?;
        edges.push(DependencyRef::required(
            DependencyKind::FamilyVersion,
            DependencyTarget::family_version(&target),
        ));
        let previous = load_target_snapshot(db_pool, config, &plan.family, target.version).await?;
        let look_artifacts = target_artifact_bindings(&previous.document);
        dependencies.extend(edges.iter().cloned());
        families.push((plan, target, pools, edges, look_artifacts));
    }
    dependencies.sort();
    dependencies.dedup();
    crate::pool::complete_observation(db_pool, observed, &dependencies).await?;
    let snapshot = observed.snapshot_for(&dependencies)?;
    let native_snapshot = observed.snapshot_for(&prefit_native)?;
    let published_snapshot = observed.snapshot_for(&prefit_published)?;
    let sources = source_identity::sources().storage();
    let server_job = ownership.server_id();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let current = model_store::execution_current(
        &mut tx,
        lease(ownership, &server_job),
        &sources,
        &dependencies,
        &snapshot,
    )
    .await?;
    if !current {
        return Ok((
            component_unavailable(plans, "recipe fit inputs changed"),
            Vec::new(),
        ));
    }
    let mut anchors = BTreeMap::new();
    for (plan, target, ..) in &families {
        if !model_store::family_head(&mut tx, &plan.family_id)
            .await?
            .is_some_and(|head| head.target == *target && head.applicability.is_current())
        {
            return Ok((
                component_unavailable(plans, "family pin changed during recipe fit"),
                Vec::new(),
            ));
        }
        let subject = SubjectKey::for_family(&plan.family_id);
        anchors.insert(
            plan.family_id.clone(),
            model_store::subject_state(&mut tx, &subject)
                .await?
                .and_then(|state| state.anchor_revision),
        );
        model_store::clear_fit_attempt(&mut tx, &subject).await?;
        model_store::resolve_fit_hold(&mut tx, &subject).await?;
    }
    let gauge = fit.components.first();
    let gauge_value = gauge.map_or(0.0, |gauge| gauge_value(&fit.bodies, gauge));
    let body_versions = persist_body_states(
        &mut tx,
        config,
        plans[0],
        fit,
        body_modes,
        gauge,
        gauge_value,
        snapshot_version,
        &prefit_native,
        &native_snapshot,
        &prefit_published,
        &published_snapshot,
        &options,
        now,
    )
    .await?;
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let mut outcomes = Vec::new();
    let mut candidates = Vec::new();
    let mut touched = Vec::new();
    for (plan, target, pools, edges, look_artifacts) in &families {
        for (member, pool) in pools {
            let membership = membership(
                pool,
                &partitions[&(member.body.clone(), member.realization.clone())],
            )?;
            let (native, recipe) = persist_realization(
                &mut tx,
                config,
                target,
                member,
                &control_evidence
                    .get(&member.realization)
                    .cloned()
                    .unwrap_or_default(),
                fit,
                &body_versions,
                look_artifacts,
                &membership,
                edges,
                &prefit_native,
                &prefit_published,
                safety,
                now,
            )
            .await?;
            let subject = ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            };
            for version in [native, recipe].into_iter().flatten() {
                let candidate = ModelVersionId::BodyRealization {
                    realization: looklab_schema::BodyRealizationVersionId {
                        realization: member.realization.clone(),
                        version,
                        target: target.clone(),
                    },
                };
                schedule_candidate(&mut tx, &subject, &candidate, now).await?;
                candidates.push((subject.key(), candidate, target.clone()));
            }
            touched.push(TouchedEpoch {
                body: member.body.clone(),
                epoch: member.realization.epoch.get(),
                snapshot_version,
                snapshot_root: snapshot_root.to_owned(),
                published_state_version: body_versions[&member.body].published,
            });
            outcomes.push((
                member.body.clone(),
                plan.family.clone(),
                RefitOutcome::Published(target.version.get()),
            ));
        }
        record_joint_fingerprint(
            &mut tx,
            &plan.family_id,
            &fingerprints[&plan.family_id],
            Some(&refresh.native_key),
            &refresh.support,
            now,
        )
        .await?;
    }
    if refresh.computed_native {
        record_native_stage(&mut tx, &refresh.native_key, plans, fit, now).await?;
    }
    tx.commit().await?;
    for (subject, candidate, target) in candidates {
        let pending =
            model_store::pending_generation(&mut *db_pool.acquire().await?, &subject).await?;
        select_experimental(
            db_pool,
            ownership,
            &subject,
            &candidate,
            &target,
            pending,
            anchors[&target.family],
            now,
        )
        .await?;
    }
    ack_observed_plans(db_pool, plans, observed_plans, now).await?;
    Ok((outcomes, touched))
}

async fn fit_component(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plans: &[&FamilyPlan],
    force: bool,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(
    Vec<(UploadBodyId, LookSlug, RefitOutcome)>,
    Vec<TouchedEpoch>,
)> {
    let server_job = ownership.server_id();
    let sources = source_identity::sources().storage();
    let now = now_unix();
    let mut observed_plans: BTreeMap<LookId, ObservedPlan> = BTreeMap::new();
    let mut observed_anchors: BTreeMap<LookId, Option<u32>> = BTreeMap::new();
    {
        let mut conn = db_pool.acquire().await?;
        for plan in plans {
            observed_plans.insert(plan.family_id.clone(), observe_plan(db_pool, plan).await?);
            observed_anchors.insert(
                plan.family_id.clone(),
                model_store::subject_state(&mut conn, &SubjectKey::for_family(&plan.family_id))
                    .await?
                    .and_then(|state| state.anchor_revision),
            );
        }
    }
    let mut member_pools: Vec<(ScopeMember, LookPool)> = Vec::new();
    for plan in plans {
        for member in &plan.members {
            if TransformDir::new(&config.transforms)
                .load_optional(&member.body)?
                .is_none()
            {
                continue;
            }
            let pool = crate::pool::build(
                db_pool,
                config,
                &member.body,
                &plan.family,
                &member.realization,
                &member.scope,
            )
            .await?;
            if !pool.images.is_empty() {
                member_pools.push((member.clone(), pool));
            }
        }
    }
    if member_pools.is_empty() {
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            plans
                .iter()
                .flat_map(|plan| {
                    plan.members.iter().map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Unavailable(
                                "no eligible evidence enters the component fit".to_owned(),
                            ),
                        )
                    })
                })
                .collect(),
            Vec::new(),
        ));
    }
    crate::pool::resolve_contributors(member_pools.iter_mut().map(|(_, pool)| pool))?;
    let mut observed = crate::pool::EvidenceObservation::merge(
        member_pools.iter().map(|(_, pool)| &pool.observation),
    )?;
    crate::pool::complete_observation(
        db_pool,
        &mut observed,
        &source_identity::sources().dependencies(),
    )
    .await?;
    let mut one_group = BTreeSet::new();
    for plan in plans {
        let capture_groups = native_group_count(
            member_pools
                .iter()
                .filter(|(_, pool)| pool.look == plan.family)
                .map(|(_, pool)| pool),
        )?;
        if capture_groups < 2 {
            one_group.insert(plan.family_id.clone());
        }
        {
            let mut conn = db_pool.acquire().await?;
            let members: Vec<ScopeMember> = plans
                .iter()
                .filter(|candidate| candidate.family_id == plan.family_id)
                .flat_map(|candidate| candidate.members.iter().cloned())
                .collect();
            let names = body_display_names(snapshot_root, &members);
            note_missing_capture_groups(
                &mut conn,
                &plan.family_id,
                &members,
                &names,
                capture_groups,
                now_unix(),
            )
            .await?;
        }
        if capture_groups == 0 {
            ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
            return Ok((
                plans
                    .iter()
                    .flat_map(|plan| {
                        plan.members.iter().map(|member| {
                            (
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::Unavailable(
                                    "no eligible native images remain after excluding unsupported settings"
                                        .to_owned(),
                                ),
                            )
                        })
                    })
                    .collect(),
                Vec::new(),
            ));
        }
        if capture_groups < 2 && plan.kind == PlanKind::Qualified {
            ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
            return Ok((
                plans
                    .iter()
                    .flat_map(|plan| {
                        plan.members.iter().map(|member| {
                            (
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::Unavailable(
                                    "missing independent capture groups for a held-out family fold"
                                        .to_owned(),
                                ),
                            )
                        })
                    })
                    .collect(),
                Vec::new(),
            ));
        }
    }
    if admitted_scoring_pending(
        db_pool,
        member_pools.iter().map(|(member, pool)| (member, pool)),
    )
    .await?
    {
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            component_unavailable(plans, QUALIFIED_SCORING_PENDING),
            Vec::new(),
        ));
    }
    let scores = load_consistency_scores(db_pool, &member_pools).await?;
    let mut training_pools: Vec<LookPool> = Vec::new();
    let mut partitions: BTreeMap<(UploadBodyId, BodyRealizationId), Partition> = BTreeMap::new();
    for (member, pool) in &member_pools {
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        let partition = partition_pool(pool, &subject)?;
        training_pools.push(training_pool(pool, &partition)?);
        partitions.insert((member.body.clone(), member.realization.clone()), partition);
    }
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let roots = roots::load_family(&training_pools, &scores)?;
    let weighted = weights::weigh_family(&training_pools, &params, &roots.weights, &scores)?;
    let contributors = weights::family_contributor_index(&training_pools, &scores);
    drop(training_pools);
    let participating: BTreeSet<(UploadBodyId, BodyRealizationId)> = member_pools
        .iter()
        .filter(|(_, pool)| !weighted.body_entries_native(pool).is_empty())
        .map(|(member, _)| (member.body.clone(), member.realization.clone()))
        .collect();
    let mut lineage = load_lineage(db_pool, config, &member_pools, &participating).await?;
    if !lineage.authoritative_missing.is_empty() {
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            plans
                .iter()
                .flat_map(|plan| {
                    plan.members.iter().map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Unavailable(
                                "admitted lineage state is not recoverable".to_owned(),
                            ),
                        )
                    })
                })
                .collect(),
            Vec::new(),
        ));
    }
    let options = fit_options(config);
    let fingerprints = plans
        .iter()
        .map(|plan| {
            Ok((
                plan.family_id.clone(),
                family_fingerprint(plan, &member_pools, &scores, &options)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut family_data = Vec::new();
    let mut previous: BTreeMap<LookId, TargetSnapshot> = BTreeMap::new();
    let mut dirty = force;
    let designation =
        component_designation(db_pool, member_pools.iter().map(|(member, _)| &member.body)).await?;
    for plan in plans {
        let snapshot = match &plan.head {
            Some(head) => Some(
                load_target_snapshot(db_pool, config, &plan.family, head.target.version).await?,
            ),
            None => None,
        };
        if let Some(snapshot) = snapshot {
            if relative_gauge(&snapshot.record).is_none() {
                let version = plan
                    .head
                    .as_ref()
                    .map_or(0, |head| head.target.version.get());
                return Ok((
                    plan.members
                        .iter()
                        .map(|member| {
                            (
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::MigrationRequired(version),
                            )
                        })
                        .collect(),
                    Vec::new(),
                ));
            }
            previous.insert(plan.family_id.clone(), snapshot);
        }
        if !force {
            let subject = SubjectKey::for_family(&plan.family_id);
            let mut conn = db_pool.acquire().await?;
            let stored = model_store::pool_fingerprint(&mut conn, &subject).await?;
            if !pool_fingerprint_matches(stored.as_deref(), &fingerprints[&plan.family_id]) {
                dirty = true;
            }
        }
    }
    let reanchor: BTreeSet<LookId> = plans
        .iter()
        .filter(|plan| reanchor_pending(designation.as_ref(), previous.get(&plan.family_id)))
        .map(|plan| plan.family_id.clone())
        .collect();
    dirty |= !reanchor.is_empty();
    if !dirty {
        let mut touched = Vec::new();
        for plan in plans {
            touched.extend(
                diagnose_members(
                    db_pool,
                    config,
                    ownership,
                    plan,
                    snapshot_version,
                    snapshot_root,
                )
                .await?,
            );
        }
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((Vec::new(), touched));
    }
    let mut targets: BTreeMap<LookSlug, FamilyTargetId> = plans
        .iter()
        .map(|plan| (plan.family.clone(), current_fit_target(plan)))
        .collect();
    for plan in plans {
        let target = targets
            .get(&plan.family)
            .cloned()
            .ok_or_else(|| WorkerError::Data("missing component target".to_owned()))?;
        family_data.push(free_family(
            target,
            previous
                .get(&plan.family_id)
                .map(|snapshot| &snapshot.record),
        ));
    }
    let realization_targets: BTreeMap<BodyRealizationId, FamilyTargetId> = member_pools
        .iter()
        .map(|(member, pool)| {
            (
                member.realization.clone(),
                targets
                    .get(&pool.look)
                    .cloned()
                    .expect("every plan has a target"),
            )
        })
        .collect();
    let mut prepared_modes = body_modes_for_members(&member_pools)?;
    rebind_lineage_modes(&mut lineage, &mut prepared_modes)?;
    let native_endpoint = config
        .native_endpoint
        .as_deref()
        .map(StoredNativeEndpoint::load)
        .transpose()?
        .map(|endpoint| endpoint.rebind(&mut prepared_modes))
        .transpose()?;
    let BuiltBodies {
        bodies: bodies_data,
        modes: mut body_modes,
        admitted,
        control: control_evidence,
    } = build_bodies(
        &member_pools,
        &weighted,
        &contributors,
        &realization_targets,
        &partitions,
        &prepared_modes,
        true,
    )?;
    drop(weighted);
    drop(contributors);
    if bodies_data.is_empty() {
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            component_unavailable(
                plans,
                "no native evidence with an observed WB mode enters the component fit",
            ),
            Vec::new(),
        ));
    }
    let shift = match &designation {
        Some(designation) => {
            apply_designation(
                db_pool,
                config,
                designation,
                &mut lineage,
                &bodies_data,
                &mut body_modes,
            )
            .await?
        }
        None => None,
    };
    let designation = designation.filter(|_| shift.is_some());
    let reanchor = if designation.is_some() {
        reanchor
    } else {
        BTreeSet::new()
    };
    let prior_attempts: BTreeMap<LookId, Option<model_store::FitAttempt>> = {
        let mut conn = db_pool.acquire().await?;
        let mut attempts = BTreeMap::new();
        for plan in plans {
            let subject = SubjectKey::for_family(&plan.family_id);
            attempts.insert(
                plan.family_id.clone(),
                model_store::fit_attempt(&mut conn, &subject).await?,
            );
        }
        attempts
    };
    let mut resume_inventories = BTreeMap::new();
    let mut resume = component_checkpoint(&prior_attempts)
        .map(|checkpoint| {
            resume_inventories = checkpoint.inventories;
            checkpoint.state
        })
        .filter(|state| state.generation.resumable());
    if let Some(state) = &mut resume
        && (rebind_hier_state(state, &resume_inventories, &mut prepared_modes).is_err()
            || shift.is_some()
                && !lineage
                    .gauge
                    .as_ref()
                    .is_some_and(|saved| resumes_in_gauge(state, &saved.gauge)))
    {
        resume = None;
    }
    if let Some(state) = &resume {
        tracing::info!(
            outer_iterations = state.outer_iterations,
            "component fit resumes from its checkpoint"
        );
    }
    let mut hier_options = hier_options(
        config,
        &lineage,
        &bodies_data,
        resume.filter(|_| native_endpoint.is_none()),
        BodyPin::Free,
    );
    let mut input = HierInput {
        families: family_data,
        bodies: bodies_data,
    };
    let native_evidence = component_native_evidence(plans, &member_pools, &scores, &options)?;
    if !force
        && reanchor.is_empty()
        && let Some(refresh) = fit_recipe_refresh(
            db_pool,
            &mut input,
            &mut hier_options,
            native_evidence,
            plans,
            &fingerprints,
        )
        .await?
    {
        return publish_component_recipe_refresh(
            db_pool,
            config,
            ownership,
            plans,
            &observed_plans,
            &member_pools,
            &partitions,
            &scores,
            &refresh,
            &body_modes,
            &control_evidence,
            &fingerprints,
            &mut observed,
            snapshot_version,
            snapshot_root,
        )
        .await;
    }
    targets = reserve_fit_targets(db_pool, plans, &mut input, now).await?;
    let native_key = component_native_key(&input, &mut hier_options, native_evidence);
    let native_support = capture_previous_support(&input);
    log_fit_input(&input);
    let fitted = match &native_endpoint {
        Some(endpoint) => certify_native_endpoint(&input, &hier_options, endpoint),
        None => fit_with_checkpoint(&input, &mut hier_options, fit_hierarchical),
    };
    drop(input);
    let mut fit = match fitted {
        Ok(fit) => fit,
        Err(looklab_fit::FitError::NoImages) => {
            ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
            return Ok((
                component_unavailable(
                    plans,
                    "no native images remain after partition and eligibility",
                ),
                Vec::new(),
            ));
        }
        Err(looklab_fit::FitError::NoModelErrorEvidence) => {
            let mut conn = db_pool.acquire().await?;
            for plan in plans {
                let subject = SubjectKey::for_family(&plan.family_id);
                model_store::record_pool_fingerprint(
                    &mut conn,
                    &subject,
                    &fingerprints[&plan.family_id],
                    now,
                )
                .await?;
            }
            drop(conn);
            ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
            return Ok((
                plans
                    .iter()
                    .flat_map(|plan| {
                        plan.members.iter().map(|member| {
                            (
                                member.body.clone(),
                                plan.family.clone(),
                                RefitOutcome::Unavailable(
                                    "missing independent capture groups for held-out model error"
                                        .to_owned(),
                                ),
                            )
                        })
                    })
                    .collect(),
                Vec::new(),
            ));
        }
        Err(error) => return Err(WorkerError::Fit(error)),
    };
    hier_options.resume = None;
    log_fit_result(&fit.diagnostics, fit.numerically_publishable());
    if !fit.numerically_publishable() {
        let state = serde_json::to_string(&StoredCheckpoint {
            state: fit.state.clone(),
            inventories: body_modes.clone(),
        })?;
        let diagnostics = serde_json::json!({
            "converged": fit.diagnostics.converged,
            "evaluations": fit.diagnostics.evaluations,
            "outer_iterations": fit.diagnostics.outer_iterations,
            "limitations": fit.diagnostics.limitations,
        })
        .to_string();
        let mut tx = model_store::begin_immediate(db_pool).await?;
        for plan in plans {
            let subject = SubjectKey::for_family(&plan.family_id);
            let first_attempt = prior_attempts
                .get(&plan.family_id)
                .and_then(|attempt| attempt.as_ref())
                .map_or(now, |attempt| attempt.started_at);
            let consecutive = model_store::record_fit_attempt(
                &mut tx,
                &subject,
                FAMILY_BLOCK,
                Some(&FitCheckpoint::new(state.clone())),
                now,
            )
            .await?;
            if consecutive >= config.max_consecutive_nonconverged {
                model_store::open_fit_hold(
                    &mut tx,
                    &subject,
                    consecutive,
                    first_attempt,
                    now,
                    &diagnostics,
                )
                .await?;
            }
        }
        tx.commit().await?;
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            plans
                .iter()
                .flat_map(|plan| {
                    plan.members.iter().map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::NotConverged(targets[&plan.family].version.get()),
                        )
                    })
                })
                .collect(),
            Vec::new(),
        ));
    }
    {
        let mut tx = model_store::begin_immediate(db_pool).await?;
        for plan in plans {
            let subject = SubjectKey::for_family(&plan.family_id);
            model_store::clear_fit_attempt(&mut tx, &subject).await?;
            model_store::resolve_fit_hold(&mut tx, &subject).await?;
        }
        tx.commit().await?;
    }
    for family in &mut fit.families {
        if one_group.contains(&family.target.family) {
            clear_family_support(family);
        }
    }
    let gauge = fit
        .components
        .iter()
        .find(|gauge| {
            member_pools
                .iter()
                .any(|(member, _)| member.body.as_str() == gauge.designated.as_str())
        })
        .cloned();
    let gauge_value = gauge
        .as_ref()
        .map_or(0.0, |gauge| gauge_value(&fit.bodies, gauge));
    let mut all_gates_pass = true;
    for plan in plans {
        let target = targets
            .get(&plan.family)
            .cloned()
            .ok_or_else(|| WorkerError::Data("missing component target".to_owned()))?;
        let Some(family) = fit.family_of(&plan.family_id) else {
            all_gates_pass = false;
            continue;
        };
        let pools = member_pools
            .iter()
            .filter(|(_, pool)| pool.look == plan.family)
            .map(|(_, pool)| pool);
        let plan_roots = roots::load_family(pools, &scores)?;
        let candidate = candidate_estimates(&family.look, &family.probes, family.output_space);
        let (gate, _, _, gauge_use) = family_release_gate(
            db_pool,
            config,
            &params,
            plan,
            &target,
            previous.get(&plan.family_id),
            &candidate,
            plan_roots.observations.clone(),
            gauge_value,
            designation
                .as_ref()
                .filter(|_| reanchor.contains(&plan.family_id)),
            designation.as_ref(),
            shift.as_ref(),
        )
        .await?;
        tracing::info!(
            family = %plan.family,
            version = target.version.get(),
            passed = gate.passed,
            reanchor = gate.kind == GateKind::ReAnchor,
            "release gate"
        );
        if !gate.passed {
            db::insert_gate_failure(
                db_pool,
                plan.family.as_str(),
                target.version.get(),
                &gate_failure_json(&gate, gauge_use.as_ref())?,
                now,
            )
            .await?;
            all_gates_pass = false;
        }
    }
    if !all_gates_pass {
        ack_observed_plans(db_pool, plans, &observed_plans, now_unix()).await?;
        return Ok((
            plans
                .iter()
                .flat_map(|plan| {
                    plan.members.iter().map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::Held(targets[&plan.family].version.get()),
                        )
                    })
                })
                .collect(),
            Vec::new(),
        ));
    }
    let mut shared_deps = source_identity::sources().dependencies();
    shared_deps.push(DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_global(),
    ));
    for plan in plans {
        shared_deps.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_family(&plan.family_id),
        ));
    }
    let mut shared_bodies: Vec<&UploadBodyId> = member_pools
        .iter()
        .map(|(member, _)| &member.body)
        .collect();
    shared_bodies.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    shared_bodies.dedup();
    for body in shared_bodies {
        shared_deps.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_body(body),
        ));
    }
    for (member, pool) in &member_pools {
        shared_deps.push(DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
                member.body.clone(),
                snapshot_version,
            )),
        ));
        shared_deps.push(DependencyRef::required(
            DependencyKind::Transform,
            DependencyTarget::transform(&member.body, pool.transforms.version()),
        ));
        if let Ok(bytes) = TransformDir::new(&config.transforms).snapshot(&member.body) {
            let hash = Sha256Hex::from_bytes(Sha256::digest(&bytes).into());
            if let Ok(id) = ProfileId::new(hash.to_hex()) {
                shared_deps.push(DependencyRef::required(
                    DependencyKind::Profile,
                    DependencyTarget::profile(&id, pool.transforms.version()),
                ));
            }
        }
        for image in &pool.images {
            if image.role != EvidenceRole::Native || !image.is_eligible() {
                continue;
            }
            if let Ok(contribution) = ContributionRef::new(image.contribution.id.as_str()) {
                shared_deps.push(DependencyRef::required(
                    DependencyKind::Contribution,
                    DependencyTarget::contribution(&contribution),
                ));
            }
            if let Ok(image_ref) = ImageRef::new(image.image.id.as_str()) {
                shared_deps.push(DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(&image_ref),
                ));
            }
            if let Ok(standing) = StandingRef::new(image.credential.id.as_str()) {
                shared_deps.push(DependencyRef::required(
                    DependencyKind::Standing,
                    DependencyTarget::standing(&standing),
                ));
            }
            if let Ok(identity) = IdentityResolutionRef::new(image.credential.id.as_str()) {
                shared_deps.push(DependencyRef::required(
                    DependencyKind::IdentityResolution,
                    DependencyTarget::identity_resolution(&identity),
                ));
            }
        }
    }
    if let Ok(probe_set) = ProbeSetId::new(PROBE_SET) {
        shared_deps.push(DependencyRef::required(
            DependencyKind::ProbeSet,
            DependencyTarget::probe_set(&probe_set),
        ));
    }
    if let Ok(digest) = effective_options_digest(&options) {
        shared_deps.push(DependencyRef::required(
            DependencyKind::EffectiveOptions,
            DependencyTarget::effective_options(digest),
        ));
    }
    shared_deps.sort();
    shared_deps.dedup();
    let prefit_native = prefit_body_dependencies(
        config,
        plans,
        &member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Native,
    )?;
    let prefit_published = prefit_body_dependencies(
        config,
        plans,
        &member_pools,
        snapshot_version,
        &options,
        BodyStateStage::Published,
    )?;
    let mut all = prefit_native.clone();
    all.extend(prefit_published.iter().cloned());
    crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
    let prefit_native_snapshot = observed.snapshot_for(&prefit_native)?;
    let prefit_published_snapshot = observed.snapshot_for(&prefit_published)?;
    let body_versions = {
        let mut tx = model_store::begin_immediate(db_pool).await?;
        let versions = persist_body_states(
            &mut tx,
            config,
            plans[0],
            &fit,
            &body_modes,
            gauge.as_ref(),
            gauge_value,
            snapshot_version,
            &prefit_native,
            &prefit_native_snapshot,
            &prefit_published,
            &prefit_published_snapshot,
            &options,
            now,
        )
        .await?;
        tx.commit().await?;
        versions
    };
    let mut outcomes = Vec::new();
    let mut touched = Vec::new();
    for plan in plans {
        let target = targets
            .get(&plan.family)
            .cloned()
            .ok_or_else(|| WorkerError::Data("missing component target".to_owned()))?;
        let Some(family) = fit.family_of(&plan.family_id) else {
            continue;
        };
        let pools = member_pools
            .iter()
            .filter(|(_, pool)| pool.look == plan.family)
            .map(|(_, pool)| pool);
        let plan_roots = roots::load_family(pools, &scores)?;
        let candidate = candidate_estimates(&family.look, &family.probes, family.output_space);
        let candidate_probes = stored_probes(&family.look, &family.probes);
        let (gate, anchor_id, published_gated, gauge_use) = family_release_gate(
            db_pool,
            config,
            &params,
            plan,
            &target,
            previous.get(&plan.family_id),
            &candidate,
            plan_roots.observations.clone(),
            gauge_value,
            designation
                .as_ref()
                .filter(|_| reanchor.contains(&plan.family_id)),
            designation.as_ref(),
            shift.as_ref(),
        )
        .await?;
        tracing::info!(
            family = %plan.family,
            version = target.version.get(),
            passed = gate.passed,
            reanchor = gate.kind == GateKind::ReAnchor,
            "release gate"
        );
        if !gate.passed {
            db::insert_gate_failure(
                db_pool,
                plan.family.as_str(),
                target.version.get(),
                &gate_failure_json(&gate, gauge_use.as_ref())?,
                now,
            )
            .await?;
            for member in &plan.members {
                outcomes.push((
                    member.body.clone(),
                    plan.family.clone(),
                    RefitOutcome::Held(target.version.get()),
                ));
            }
            if let Some(entry) = observed_plans.get(&plan.family_id) {
                ack_observed_plan(db_pool, plan, entry, now_unix()).await?;
            }
            continue;
        }
        let plan_pools: Vec<_> = member_pools
            .iter()
            .filter(|(member, _)| {
                plan.members
                    .iter()
                    .any(|entry| entry.realization == member.realization)
            })
            .cloned()
            .collect();
        let summary = provenance_summary(
            family,
            &plan_pools,
            anchor_id,
            &plan_roots,
            snapshot_version,
            now,
        )?;
        let document_provenance = embedded_provenance(family, &summary);
        let maker = plan_pools.first().map_or_else(
            || plan.family.as_str().to_owned(),
            |(_, pool)| pool.body.make().to_owned(),
        );
        let (document, document_bytes) = look_document(
            &plan.family,
            target.version.get(),
            family,
            &maker,
            &document_provenance,
        )?;
        let release = ReleaseRecord {
            version: target.version.get(),
            gauge: gauge_value,
            gauge_convention: GaugeConvention::Relative,
            anchor: anchor_id,
            clip_k: family.clip_k,
            output_space: family.output_space,
            probes: candidate_probes,
            gated_since_anchor: published_gated,
            converged: fit.diagnostics.converged,
            gate: Some(gate.clone()),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::of(family.held_out),
            gauge_designation: gauge_use,
            provenance: summary,
            created_at: now,
        };
        let projection_pools: Vec<LookPool> = plan_pools
            .iter()
            .map(|(_, pool)| native_only(pool))
            .collect();
        let target_deps = target_dependencies(
            config,
            plan,
            &plan_pools,
            &plan_roots,
            snapshot_version,
            &options,
            &partitions,
            BodyStateStage::Native,
        )?;
        let mut split_deps = {
            let mut dependencies = target_deps.clone();
            dependencies.extend(crate::pool::stage_dependencies(
                &projection_pools,
                crate::pool::EvidenceStage::Native,
            ));
            dependencies.sort();
            dependencies.dedup();
            dependencies
        };
        let safety = CandidateSafety {
            numerical: SafetyCheck::Passed,
            release_gates: SafetyCheck::Passed,
        };
        let observed_pending = observed_plans
            .get(&plan.family_id)
            .map_or(PendingGeneration::new(0), |observed| observed.family);
        let weighting = weighting_dependencies(plan, &plan_pools);
        let mut all = weighting.clone();
        all.extend(prefit_native.iter().cloned());
        all.extend(prefit_published.iter().cloned());
        all.extend(target_deps.iter().cloned());
        all.extend(split_deps.iter().cloned());
        crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
        let target_snapshot = observed.snapshot_for(&target_deps)?;
        let mut split_snapshot = observed.snapshot_for(&split_deps)?;
        let facts = release_facts(&admitted, &plan.members);
        let diagnostics = prepare_member_diagnostics(
            db_pool,
            config,
            plan,
            &target,
            &plan_pools,
            &fit,
            snapshot_version,
            now,
        )
        .await?;
        let mut tx = model_store::begin_immediate(db_pool).await?;
        let published = publish_target(
            &mut tx,
            config,
            plan,
            &target,
            &document,
            &document_bytes,
            &release,
            &facts,
            &plan_roots,
            &target_deps,
            &target_snapshot,
            observed_anchors.get(&plan.family_id).copied().flatten(),
            &lease(ownership, &server_job),
            observed_pending,
            safety,
            now,
        )
        .await?;
        let family_dependency = DependencyRef::required(
            DependencyKind::FamilyVersion,
            DependencyTarget::family_version(&target),
        );
        let accepted_target = model_store::observe_dependency_snapshot(
            &mut tx,
            std::slice::from_ref(&family_dependency),
            now,
        )
        .await?;
        if !split_deps.contains(&family_dependency) {
            split_deps.push(family_dependency.clone());
        }
        split_snapshot.retain(|entry| entry.dependency != family_dependency);
        split_snapshot.extend(accepted_target);
        let look_artifacts: Vec<ArtifactBinding> = published
            .artifacts
            .iter()
            .filter(|artifact| artifact.role == ArtifactRole::Look)
            .copied()
            .collect();
        let mut candidates: Vec<(ModelSubject, ModelVersionId)> = Vec::new();
        for (member, pool) in &plan_pools {
            let partition = partitions
                .get(&(member.body.clone(), member.realization.clone()))
                .expect("every member has a partition");
            let membership = membership(pool, partition)?;
            let (native_version, recipe_version) = persist_realization(
                &mut tx,
                config,
                &target,
                member,
                &control_evidence
                    .get(&member.realization)
                    .cloned()
                    .unwrap_or_default(),
                &fit,
                &body_versions,
                &look_artifacts,
                &membership,
                &target_deps,
                &prefit_native,
                &prefit_published,
                safety,
                now,
            )
            .await?;
            for version in [native_version, recipe_version].into_iter().flatten() {
                let subject = ModelSubject::BodyRealization {
                    realization: member.realization.clone(),
                };
                let candidate = ModelVersionId::BodyRealization {
                    realization: looklab_schema::BodyRealizationVersionId {
                        realization: member.realization.clone(),
                        version,
                        target: target.clone(),
                    },
                };
                if safety.accepted() {
                    schedule_candidate(&mut tx, &subject, &candidate, now).await?;
                    candidates.push((subject, candidate));
                }
                if let Some(persisted) = body_versions.get(&member.body) {
                    touched.push(TouchedEpoch {
                        body: member.body.clone(),
                        epoch: member.realization.epoch.get(),
                        snapshot_version,
                        snapshot_root: snapshot_root.to_owned(),
                        published_state_version: persisted.published,
                    });
                }
            }
            outcomes.push((
                member.body.clone(),
                plan.family.clone(),
                RefitOutcome::Published(target.version.get()),
            ));
        }
        let family_subject = ModelSubject::SharedFamily {
            family: plan.family_id.clone(),
        };
        if safety.accepted() {
            schedule_candidate(
                &mut tx,
                &family_subject,
                &ModelVersionId::SharedFamily {
                    target: target.clone(),
                },
                now,
            )
            .await?;
        }
        record_joint_fingerprint(
            &mut tx,
            &plan.family_id,
            &fingerprints[&plan.family_id],
            fit.native_stage.as_ref().map(|_| &native_key),
            &native_support,
            now,
        )
        .await?;
        for diagnostic in diagnostics {
            let body_state = body_versions[&diagnostic.record.subject.body].published;
            persist_diagnostic(&mut tx, config, diagnostic, body_state, now).await?;
        }
        if plan.family_id == plans.last().expect("component has plans").family_id {
            record_native_stage(&mut tx, &native_key, plans, &fit, now).await?;
        }
        tx.commit().await?;
        tracing::info!(
            family = %plan.family,
            version = target.version.get(),
            members = plan.members.len(),
            accepted = safety.accepted(),
            "family subject persisted"
        );
        for (subject, candidate) in &candidates {
            if matches!(candidate, ModelVersionId::BodyRealization { .. }) {
                let pending = {
                    let mut conn = db_pool.acquire().await?;
                    model_store::pending_generation(&mut conn, &subject.key()).await?
                };
                select_experimental(
                    db_pool,
                    ownership,
                    &subject.key(),
                    candidate,
                    &target,
                    pending,
                    published.anchor,
                    now,
                )
                .await?;
            }
        }
        if let Ok(projection_weighted) =
            weights::weigh_family(&projection_pools, &params, &roots.weights, &scores)
        {
            let projection_contributors =
                weights::family_contributor_index(&projection_pools, &scores);
            for (member, pool) in &plan_pools {
                let Some(body) = fit.state.bodies.iter().find(|body| body.id == member.body) else {
                    continue;
                };
                let Some(realization) = fit.state.realizations.iter().find(|realization| {
                    realization.id == member.realization && realization.target == target
                }) else {
                    continue;
                };
                propose_firmware_split(
                    db_pool,
                    config,
                    ownership,
                    pool,
                    &target,
                    &family.look,
                    family.output_space,
                    &body.state,
                    realization.state.clip_k,
                    body_modes.get(&member.body),
                    &projection_weighted,
                    &projection_contributors,
                    &split_deps,
                    &split_snapshot,
                    &options,
                )
                .await;
            }
        } else {
            tracing::warn!(family = %plan.family, "firmware split weighting failed");
        }
        if let Some(entry) = observed_plans.get(&plan.family_id) {
            ack_observed_plan(db_pool, plan, entry, now).await?;
        }
        if plan.kind == PlanKind::Qualified {
            update_reputation(
                db_pool,
                &plan.family,
                target.version.get(),
                &plan_pools,
                previous
                    .get(&plan.family_id)
                    .map(|snapshot| snapshot.record.created_at),
                lease(ownership, &server_job),
                &sources,
                &target_deps,
                &target_snapshot,
            )
            .await?;
        }
    }
    Ok((outcomes, touched))
}

/// Whether a stored diagnostic fingerprint matches the inputs of this fit.
fn diagnostic_unchanged(stored: Option<&str>, computed: &str) -> bool {
    stored == Some(computed)
}

/// Digest of a diagnostic fit's inputs, on top of the subject fingerprint.
fn diagnostic_digest(
    base: &str,
    input: &str,
    options: &str,
    snapshot_version: u64,
    transform: Option<&[u8]>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    hasher.update(DIAGNOSTIC_FIT_FORMAT.as_bytes());
    hasher.update(snapshot_version.to_le_bytes());
    hasher.update(input.as_bytes());
    hasher.update([0]);
    hasher.update(options.as_bytes());
    hasher.update([0]);
    match transform {
        Some(bytes) => {
            hasher.update([1]);
            hasher.update(Sha256::digest(bytes));
        }
        None => hasher.update([0]),
    }
    db::hex(&hasher.finalize())
}

/// Identity of a diagnostic fit's inputs. The subject fingerprint covers the
/// experimental pool that shapes the stored record; the debug forms cover
/// exactly what the deterministic fit consumes.
#[allow(clippy::too_many_arguments)]
fn diagnostic_fingerprint(
    subject: &SubjectKey,
    pool: &LookPool,
    target: &FamilyTargetId,
    input: &HierInput,
    options: &HierOptions,
    member: &ScopeMember,
    transform: Option<&[u8]>,
    snapshot_version: u64,
) -> Result<String> {
    let mut partitions = BTreeMap::new();
    partitions.insert(
        (member.body.clone(), member.realization.clone()),
        partition_pool(pool, subject)?,
    );
    let base = subject_fingerprint(
        subject,
        std::slice::from_ref(pool),
        &RootData::default(),
        target,
        &options.fit,
        &partitions,
        &FitQualification::default(),
        &ConsistencyScores::new(),
    )?;
    Ok(diagnostic_digest(
        &base,
        &format!("{input:?}"),
        &diagnostic_options(options),
        snapshot_version,
        transform,
    ))
}

/// The options in a diagnostic fingerprint: every field except `threads`.
fn diagnostic_options(options: &HierOptions) -> String {
    let options = HierOptions {
        threads: looklab_fit::FitThreads::SERIAL,
        ..options.clone()
    };
    format!("{options:?}")
}

/// Fingerprint of the latest stored diagnostic for `subject`, when it has one.
async fn stored_diagnostic_fingerprint(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    subject: &SubjectKey,
) -> Result<Option<String>> {
    let mut conn = db_pool.acquire().await?;
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM model_realization_revisions
         WHERE subject_key = ? AND estimator = 'diagnostic'
         ORDER BY version DESC LIMIT 1",
    )
    .bind(subject.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(id) = id else {
        return Ok(None);
    };
    let Ok(id) = RealizationRevisionId::new(id) else {
        return Ok(None);
    };
    let Some(revision) = model_store::realization_revision(&mut conn, &id).await? else {
        return Ok(None);
    };
    drop(conn);
    match crate::model_assessment::diagnostics::load(db_pool, config, &revision).await {
        Ok(Some(diagnostics)) => Ok(diagnostics.fingerprint),
        _ => Ok(None),
    }
}

struct PreparedDiagnostic {
    record: CameraLocalDiagnostics,
    artifacts: Vec<ArtifactBinding>,
    dependencies: Vec<DependencyRef>,
    transform_version: u32,
    control_response_version: u32,
    clip_k: f64,
    numerical: SafetyCheck,
}

async fn diagnose_members(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<Vec<TouchedEpoch>> {
    if config.native_endpoint.is_some() {
        return Ok(Vec::new());
    }
    let Some(head) = &plan.head else {
        return Ok(Vec::new());
    };
    let now = now_unix();
    let mut touched = Vec::new();
    for member in &plan.members {
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        let mut conn = db_pool.acquire().await?;
        let revisions = model_store::realization_revisions(&mut conn, Some(&subject)).await?;
        let candidates = || {
            model_store::preferred_realization_revisions(&revisions).filter(|revision| {
                revision.target == head.target
                    && revision.status == RealizationStatus::Candidate
                    && revision.safety.accepted()
            })
        };
        let body_state = candidates()
            .max_by_key(|revision| revision.version)
            .map(|revision| {
                (
                    revision.body_state_version,
                    revision.input_transform_version,
                )
            });
        let mut replacements = Vec::new();
        let projections =
            model_store::current_projections(&mut conn, &subject, ProjectionUse::ExperimentalMatch)
                .await?;
        for projection in projections {
            let looklab_schema::Applicability::Invalidated {
                reason: looklab_schema::InvalidationReason::Superseded,
            } = projection.applicability
            else {
                continue;
            };
            let Some(ModelVersionId::BodyRealization { realization }) =
                projection.selected_candidate
            else {
                continue;
            };
            if realization.target != head.target
                || projection.scope_key != ScopeKey::all()
                || projection.selected_report.is_some()
                || !revisions.iter().any(|revision| {
                    revision.version == realization.version
                        && revision.estimator == RealizationEstimator::Conditional
                })
            {
                continue;
            }
            for revision in candidates().rev() {
                if revision.estimator != RealizationEstimator::ComponentJoint {
                    continue;
                }
                let candidate = ModelVersionId::BodyRealization {
                    realization: looklab_schema::BodyRealizationVersionId {
                        realization: revision.subject.clone(),
                        version: revision.version,
                        target: revision.target.clone(),
                    },
                };
                if crate::model_assessment::candidate_capability(&mut conn, &candidate).await?
                    == Some(projection.capability)
                {
                    replacements.push(candidate);
                    break;
                }
            }
        }
        let pending = model_store::pending_generation(&mut conn, &subject).await?;
        let anchor =
            model_store::subject_state(&mut conn, &SubjectKey::for_family(&plan.family_id))
                .await?
                .and_then(|state| state.anchor_revision);
        drop(conn);
        let mut repaired = false;
        for candidate in replacements {
            repaired |= select_experimental(
                db_pool,
                ownership,
                &subject,
                &candidate,
                &head.target,
                pending,
                anchor,
                now,
            )
            .await?;
        }
        if repaired && let Some((published_state_version, _)) = body_state {
            touched.push(TouchedEpoch {
                body: member.body.clone(),
                epoch: member.realization.epoch.get(),
                snapshot_version,
                snapshot_root: snapshot_root.to_owned(),
                published_state_version,
            });
        }
        if let Some((version, transform)) = body_state
            && let Some(diagnostic) = prepare_diagnostic(
                db_pool,
                config,
                plan,
                &head.target,
                member,
                snapshot_version,
                transform,
                now,
            )
            .await?
        {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            persist_diagnostic(&mut tx, config, diagnostic, version, now).await?;
            tx.commit().await?;
        }
    }
    Ok(touched)
}

#[allow(clippy::too_many_arguments)]
async fn prepare_member_diagnostics(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member_pools: &[(ScopeMember, LookPool)],
    fit: &impl FitOutput,
    snapshot_version: u64,
    now: i64,
) -> Result<Vec<PreparedDiagnostic>> {
    let mut diagnostics = Vec::new();
    if config.native_endpoint.is_some() {
        return Ok(diagnostics);
    }
    for (member, _) in member_pools {
        if let Some(body) = fit.bodies().iter().find(|body| body.id == member.body)
            && let Some(diagnostic) = prepare_diagnostic(
                db_pool,
                config,
                plan,
                target,
                member,
                snapshot_version,
                body.transform.version().get(),
                now,
            )
            .await?
        {
            diagnostics.push(diagnostic);
        }
    }
    Ok(diagnostics)
}

#[allow(clippy::too_many_arguments)]
async fn prepare_diagnostic(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member: &ScopeMember,
    snapshot_version: u64,
    transform_version: u32,
    now: i64,
) -> Result<Option<PreparedDiagnostic>> {
    let mut pool = crate::pool::build(
        db_pool,
        config,
        &member.body,
        &plan.family,
        &member.realization,
        &EvidenceScope::Experimental,
    )
    .await?;
    pool.images.retain(PoolImage::is_eligible);
    crate::pool::resolve_contributors(std::slice::from_mut(&mut pool))?;
    if pool.images.is_empty() {
        return Ok(None);
    }
    let subject = ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    }
    .key();
    let params = TrustParams::default();
    let scores = ConsistencyScores::new();
    let weighted = weights::weigh(
        &pool,
        &params,
        &crate::roots::RootWeights::default(),
        &scores,
    )?;
    let contributors = weights::contributor_index(&pool, &scores);
    let mut images = Vec::new();
    let epoch = pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == member.realization.epoch.get())
        .ok_or_else(|| WorkerError::Data("diagnostic epoch is absent".to_owned()))?;
    let modes = mode_maps(&[epoch], &physical_wb_modes(&pool));
    let entries = weighted.fit_entries(&pool);
    let fits = weights::fit_images(&pool, &weighted, &contributors);
    for (entry, fit) in entries.iter().zip(fits) {
        let image = &pool.images[entry.0];
        images.push(HierImage {
            image: fit,
            firmware: FirmwareId::new(
                member.body.clone(),
                ControlEpochId::new(member.realization.epoch.get()),
                &image.contribution.firmware,
            )?,
            wb_mode: wb_class(
                epoch,
                &image.settings,
                &modes,
                image.physical.as_ref().map(|physical| &physical.wb_mode),
            )
            .unwrap_or(UNKNOWN_WB_CLASS),
        });
    }
    if images.is_empty() {
        return Ok(None);
    }
    let body = BodyData {
        id: member.body.clone(),
        transform: pool
            .transforms
            .input_transform(&member.body, TransformVersion::new(transform_version))?,
        default_mode: images[0].image.exposure_mode,
        default_wb_mode: UNKNOWN_WB_CLASS,
        charts: Vec::new(),
        warm: None,
        realizations: vec![RealizationData {
            id: member.realization.clone(),
            target: target.clone(),
            model: None,
            images,
            warm: None,
        }],
    };
    let input = HierInput {
        families: vec![free_family(target.clone(), None)],
        bodies: vec![body],
    };
    let options = hier_options(
        config,
        &Lineage::default(),
        &input.bodies,
        None,
        BodyPin::Free,
    );
    // A body without a transform file is reported elsewhere; the diagnostic
    // fingerprint must not turn it into a job failure.
    let transform = TransformDir::new(&config.transforms)
        .snapshot(&member.body)
        .ok();
    let fingerprint = diagnostic_fingerprint(
        &subject,
        &pool,
        target,
        &input,
        &options,
        member,
        transform.as_deref(),
        snapshot_version,
    )?;
    if diagnostic_unchanged(
        stored_diagnostic_fingerprint(db_pool, config, &subject)
            .await?
            .as_deref(),
        &fingerprint,
    ) {
        return Ok(None);
    }
    let fit = match fit_hierarchical(&input, &options) {
        Ok(fit) => fit,
        Err(looklab_fit::FitError::NoImages | looklab_fit::FitError::NoModelErrorEvidence) => {
            return Ok(None);
        }
        Err(error) => return Err(WorkerError::Fit(error)),
    };
    let Some(family) = fit.family_of(&plan.family_id) else {
        return Ok(None);
    };
    let gauge = fit
        .components
        .iter()
        .find(|gauge| gauge.designated.as_str() == member.body.as_str())
        .ok_or_else(|| WorkerError::Data("camera fit has no component gauge".to_owned()))?;
    let gauge_value = gauge_value(&fit.bodies, gauge);
    let gauge_artifact = GaugeArtifact {
        designated: member.body.clone(),
        exposure_mode: gauge.exposure_mode.0,
        wb_mode: gauge.wb_mode.0,
        inventory: Some(modes.clone()),
        anchored_delta: gauge.anchored_delta,
        gauge: gauge_value,
        convention: GaugeConvention::Relative,
    };
    let gauge_binding = store_binding(
        config,
        &serde_json::to_vec(&gauge_artifact)?,
        ArtifactRole::Gauge,
    )?;
    let summary = provenance_summary(
        family,
        std::slice::from_ref(&(member.clone(), pool.clone())),
        target.version.get(),
        &RootData::default(),
        snapshot_version,
        now,
    )?;
    let provenance = embedded_provenance(family, &summary);
    let maker = pool.body.make().to_owned();
    let (_document, document_bytes) = look_document(
        &plan.family,
        target.version.get(),
        family,
        &maker,
        &provenance,
    )?;
    let look_binding = store_binding(config, &document_bytes, ArtifactRole::Look)?;
    let clip_k = fit
        .native_realization_warm(&member.realization, target)
        .map_or(family.clip_k, |state| state.clip_k);
    let partition = partition_pool(&pool, &subject)?;
    let membership = membership(&pool, &partition)?;
    let local_body = fit
        .bodies
        .iter()
        .find(|body| body.id == member.body)
        .ok_or_else(|| WorkerError::Data("diagnostic fit produced no body".to_owned()))?;
    let transform_binding = store_binding(
        config,
        &serde_json::to_vec(&local_body.transform)?,
        ArtifactRole::InputTransform,
    )?;
    let native_warm = fit
        .native_body_warm(&member.body)
        .unwrap_or_else(|| BodyWarmStart {
            delta: local_body.transform.delta(),
            exposure: local_body.exposure.clone(),
            wb: local_body.wb.clone(),
        });
    let local_params = match_params(
        &member.body,
        MatchStage::Native,
        &local_body.transform,
        &native_warm.exposure,
        &native_warm.wb,
        &modes,
    )?;
    let params_binding = store_binding(
        config,
        &serde_json::to_vec(&local_params)?,
        ArtifactRole::BodyRealizationParams,
    )?;
    let zero_crm = ControlResponseModel::zeroed(
        &pool.resources.schema,
        member.realization.epoch.get(),
        &member.realization.native_sim,
        1,
    )?;
    let crm_binding = store_binding(
        config,
        &encode_crm(&zero_crm)?,
        ArtifactRole::ControlResponse,
    )?;
    let groups: Vec<EvidenceGroupId> = {
        let mut groups = BTreeSet::new();
        for image in &pool.images {
            if image.role == EvidenceRole::Native && image.is_eligible() {
                groups.insert(evidence_group(image)?);
            }
        }
        groups.into_iter().collect()
    };
    let probes = family
        .probes
        .ids
        .iter()
        .zip(&family.probes.probes)
        .map(|(id, probe)| DiagnosticProbe {
            probe: id.clone(),
            post_clip: probe.post_ucs.to_array(),
            supported: probe.supported,
            sigma_de: probe.post_sigma_de,
        })
        .collect();
    let diagnostics = CameraLocalDiagnostics {
        format: DIAGNOSTIC_FORMAT.to_owned(),
        subject: member.realization.clone(),
        target: target.clone(),
        realization: ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key(),
        realization_version: 0,
        source: DiagnosticSource {
            fitter: source_identity::sources().fitter.clone(),
            evaluator: source_identity::sources().evaluator.clone(),
            model: source_identity::sources().model.clone(),
        },
        input_transform: transform_binding.sha256,
        realization_params: params_binding.sha256,
        gauge: gauge_binding.sha256,
        control_response: crm_binding.sha256,
        groups,
        probes,
        budget: DiagnosticBudget {
            evaluations: u64::try_from(fit.diagnostics.evaluations).unwrap_or(u64::MAX),
            sweeps: fit.diagnostics.outer_iterations,
            converged: fit.diagnostics.converged,
        },
        fingerprint: Some(fingerprint),
        held_out_refit: HeldOutRefit::of(family.held_out),
    };
    let mut artifacts = vec![
        look_binding,
        gauge_binding,
        transform_binding,
        params_binding,
        crm_binding,
    ];
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(&NativeFitSummary { clip_k })?,
        ArtifactRole::NativeWarmState,
    )?);
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(&membership)?,
        ArtifactRole::EvidenceMembership,
    )?);
    let mut edges = source_identity::sources().dependencies();
    if let Ok(gauge) = GaugeId::new(gauge_binding.sha256.to_hex()) {
        edges.push(DependencyRef::required(
            DependencyKind::Gauge,
            DependencyTarget::gauge(&gauge),
        ));
    }
    edges.push(DependencyRef::required(
        DependencyKind::FamilyVersion,
        DependencyTarget::family_version(target),
    ));
    edges.push(DependencyRef::required(
        DependencyKind::Schema,
        DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
            member.body.clone(),
            snapshot_version,
        )),
    ));
    edges.push(DependencyRef::required(
        DependencyKind::Transform,
        DependencyTarget::transform(&member.body, transform_version),
    ));
    if let Ok(bytes) = TransformDir::new(&config.transforms).snapshot(&member.body) {
        let hash = Sha256Hex::from_bytes(Sha256::digest(&bytes).into());
        if let Ok(id) = ProfileId::new(hash.to_hex()) {
            edges.push(DependencyRef::required(
                DependencyKind::Profile,
                DependencyTarget::profile(&id, transform_version),
            ));
        }
    }
    for image in &pool.images {
        if image.role != EvidenceRole::Native {
            continue;
        }
        if let Ok(contribution) = ContributionRef::new(image.contribution.id.as_str()) {
            edges.push(DependencyRef::required(
                DependencyKind::Contribution,
                DependencyTarget::contribution(&contribution),
            ));
        }
        if let Ok(image_ref) = ImageRef::new(image.image.id.as_str()) {
            edges.push(DependencyRef::required(
                DependencyKind::Image,
                DependencyTarget::image(&image_ref),
            ));
        }
        if let Ok(standing) = StandingRef::new(image.credential.id.as_str()) {
            edges.push(DependencyRef::required(
                DependencyKind::Standing,
                DependencyTarget::standing(&standing),
            ));
        }
        if let Ok(identity) = IdentityResolutionRef::new(image.credential.id.as_str()) {
            edges.push(DependencyRef::required(
                DependencyKind::IdentityResolution,
                DependencyTarget::identity_resolution(&identity),
            ));
        }
    }
    if let Ok(probe_set) = ProbeSetId::new(PROBE_SET) {
        edges.push(DependencyRef::required(
            DependencyKind::ProbeSet,
            DependencyTarget::probe_set(&probe_set),
        ));
    }
    if let Ok(digest) = effective_options_digest(&fit_options(config)) {
        edges.push(DependencyRef::required(
            DependencyKind::EffectiveOptions,
            DependencyTarget::effective_options(digest),
        ));
    }
    edges.push(DependencyRef::required(
        DependencyKind::PartitionPolicy,
        DependencyTarget::partition_policy(partition_policy_digest(
            &subject,
            &partition.assessment,
        )),
    ));
    edges.sort();
    edges.dedup();
    Ok(Some(PreparedDiagnostic {
        record: diagnostics,
        artifacts,
        dependencies: edges,
        transform_version,
        control_response_version: zero_crm.version,
        clip_k,
        numerical: if fit.numerically_publishable() {
            SafetyCheck::Passed
        } else {
            SafetyCheck::Failed
        },
    }))
}

async fn persist_diagnostic(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    diagnostic: PreparedDiagnostic,
    body_state_version: BodyStateVersion,
    now: i64,
) -> Result<()> {
    let PreparedDiagnostic {
        mut record,
        mut artifacts,
        dependencies,
        transform_version,
        control_response_version,
        clip_k,
        numerical,
    } = diagnostic;
    let (_, version) =
        model_store::reserve_realization_version(conn, &record.subject, &record.target, now)
            .await?;
    record.realization_version = version.get();
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(&record)?,
        ArtifactRole::FitDiagnostic,
    )?);
    let revision = NewRealizationRevision {
        subject: &record.subject,
        version,
        stage: RealizationStage::Native,
        estimator: RealizationEstimator::Diagnostic,
        target: &record.target,
        body_state_version,
        input_transform_version: transform_version,
        realization_params_version: body_state_version.get(),
        control_response_version,
        clip_k: if clip_k.is_finite() && clip_k > 0.0 {
            clip_k
        } else {
            0.03
        },
        status: RealizationStatus::Diagnostic,
        status_reason: Some("independent camera-local native diagnostic"),
        safety: CandidateSafety {
            numerical,
            release_gates: SafetyCheck::Failed,
        },
        artifacts: &artifacts,
        dependencies: &dependencies,
    };
    model_store::insert_realization_revision(conn, &revision, now).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn firmware_projection_rows(
    pool: &LookPool,
    look: &Look,
    space: looklab_color::RgbSpace,
    body: &BodyWarmStart,
    clip: f64,
    modes: Option<&BodyModes>,
    weighted: &WeightedFamily,
    contributors: &std::collections::HashMap<looklab_trust::EffectiveContributorId, u32>,
    options: &FitOptions,
) -> Result<(Vec<ImageProjection>, Vec<FirmwareId>)> {
    let epoch = pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == pool.realization.epoch.get())
        .ok_or_else(|| {
            WorkerError::Data(format!(
                "epoch {} is not in the schema of {}",
                pool.realization.epoch.get(),
                pool.body
            ))
        })?;
    let delta = body.delta.transform();
    let mut images = Vec::new();
    let mut nuisances = Vec::new();
    let mut firmware = Vec::new();
    let mut clips = Vec::new();
    for (index, image) in pool.images.iter().enumerate() {
        if image.role != EvidenceRole::Native || !image.is_eligible() {
            continue;
        }
        let mut fit = weights::stage_fit_image(pool, weighted, contributors, index);
        let (trust_weight, sample_trust) = match fit.stage_weights.look() {
            Some(weights) if weights.trust_weight > 0.0 => {
                (weights.trust_weight, weights.sample_trust.clone())
            }
            _ => continue,
        };
        fit.trust_weight = trust_weight;
        fit.sample_trust = sample_trust;
        fit.transform = fit.transform.mul(&delta);
        let exposure_mode = epoch
            .exposure_modes
            .get(image.exposure_mode.0 as usize)
            .and_then(|mode| {
                modes.and_then(|modes| {
                    modes
                        .exposure
                        .iter()
                        .find_map(|(id, key)| (*key == mode.key).then_some(*id))
                })
            })
            .unwrap_or(image.exposure_mode);
        fit.exposure_mode = exposure_mode;
        let exposure = body
            .exposure
            .iter()
            .find(|offset| offset.mode == exposure_mode)
            .map_or(0.0, |offset| offset.offset);
        fit.exposure_hint = exposure.clamp(-8.0, 8.0);
        let wb = modes
            .and_then(|modes| {
                wb_class(
                    epoch,
                    &image.settings,
                    modes,
                    image.physical.as_ref().map(|physical| &physical.wb_mode),
                )
            })
            .and_then(|class| {
                body.wb
                    .iter()
                    .find_map(|(known, value)| (*known == class).then_some(*value))
            })
            .unwrap_or([0.0; 2]);
        nuisances.push(ImageNuisances {
            exposure,
            wb_log_r: wb[0],
            wb_log_b: wb[1],
            exposure_mode,
            contributor: fit.contributor,
            weight: fit.trust_weight,
        });
        firmware.push(
            FirmwareId::new(
                pool.body.clone(),
                ControlEpochId::new(pool.realization.epoch.get()),
                &image.contribution.firmware,
            )
            .map_err(WorkerError::Fit)?,
        );
        images.push(fit);
        clips.push(clip);
    }
    let projections = firmware_images(look, &images, &nuisances, &firmware, space, &clips, options)
        .map_err(WorkerError::Fit)?;
    Ok((projections, firmware))
}

#[allow(clippy::too_many_arguments)]
async fn propose_firmware_split(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    pool: &LookPool,
    target: &FamilyTargetId,
    look: &Look,
    space: looklab_color::RgbSpace,
    body: &BodyWarmStart,
    clip: f64,
    modes: Option<&BodyModes>,
    weighted: &WeightedFamily,
    contributors: &std::collections::HashMap<looklab_trust::EffectiveContributorId, u32>,
    dependencies: &[DependencyRef],
    snapshot: &[DependencyGeneration],
    options: &FitOptions,
) {
    let mut versions: BTreeSet<&str> = BTreeSet::new();
    for image in &pool.images {
        if image.role == EvidenceRole::Native && image.is_eligible() {
            versions.insert(image.contribution.firmware.as_str());
        }
    }
    if versions.len() < 2 {
        return;
    }
    let (projections, firmware) = match firmware_projection_rows(
        pool,
        look,
        space,
        body,
        clip,
        modes,
        weighted,
        contributors,
        options,
    ) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(body = %pool.body, %error, "firmware projection failed");
            return;
        }
    };
    if let Err(error) = crate::split::detect_and_propose(
        db_pool,
        config,
        ownership,
        crate::split::FirmwareProjection {
            pool,
            target,
            look,
            firmware: &firmware,
            projections: &projections,
        },
        dependencies,
        snapshot,
    )
    .await
    {
        tracing::warn!(body = %pool.body, %error, "firmware split proposal failed");
    }
}

fn native_only(pool: &LookPool) -> LookPool {
    LookPool {
        body: pool.body.clone(),
        look: pool.look.clone(),
        realization: pool.realization.clone(),
        resources: pool.resources.clone(),
        transforms: pool.transforms.clone(),
        images: pool
            .images
            .iter()
            .filter(|image| image.role == EvidenceRole::Native)
            .cloned()
            .collect(),
        snapshot_version: pool.snapshot_version,
        data: pool.data.clone(),
        observation: pool.observation.clone(),
    }
}

/// The native images a qualified fit may consume.
fn eligible_native_only(pool: &LookPool) -> LookPool {
    let mut native = native_only(pool);
    native.images.retain(|image| image.is_eligible());
    native
}

/// The standalone family fit identity over a plan's training pools.
fn standalone_family_fingerprint(
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    training_pools: &[LookPool],
    roots: &RootData,
    scores: &ConsistencyScores,
    options: &FitOptions,
) -> Result<String> {
    let subject = SubjectKey::for_family(&plan.family_id);
    let target = FamilyTargetId {
        family: plan.family_id.clone(),
        version: TargetVersion::new(1).expect("one is a positive target version"),
    };
    let native_pools: Vec<LookPool> = training_pools.iter().map(eligible_native_only).collect();
    let mut native_partitions = BTreeMap::new();
    for (member, pool) in member_pools {
        native_partitions.insert(
            (member.body.clone(), member.realization.clone()),
            partition_pool(&native_only(pool), &subject)?,
        );
    }
    let qualification = FitQualification::new(plan.cohort_report, plan.members.iter().cloned());
    let native = subject_fingerprint(
        &subject,
        &native_pools,
        roots,
        &target,
        options,
        &native_partitions,
        &qualification,
        scores,
    )?;
    with_recipe_evidence(&native, plan, member_pools, scores)
}

struct FamilyFingerprintInputs {
    pools: Vec<LookPool>,
    partitions: BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    roots: RootData,
    qualification: FitQualification,
}

/// The inputs a family fingerprint hashes, independent of the component fit.
fn family_fingerprint_inputs(
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    scores: &ConsistencyScores,
) -> Result<FamilyFingerprintInputs> {
    let family = &plan.family_id;
    let subject = SubjectKey::for_family(family);
    let mut pools = Vec::new();
    let mut partitions = BTreeMap::new();
    for (member, pool) in member_pools
        .iter()
        .filter(|(_, pool)| pool.look == plan.family)
    {
        let native = eligible_native_only(pool);
        partitions.insert(
            (member.body.clone(), member.realization.clone()),
            partition_pool(&native, &subject)?,
        );
        pools.push(native);
    }
    let qualification = FitQualification::new(plan.cohort_report, plan.members.iter().cloned());
    let roots = roots::load_family(&pools, scores)?;
    Ok(FamilyFingerprintInputs {
        pools,
        partitions,
        roots,
        qualification,
    })
}

fn native_family_fingerprint(
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    scores: &ConsistencyScores,
    options: &FitOptions,
) -> Result<String> {
    let inputs = family_fingerprint_inputs(plan, member_pools, scores)?;
    let target = FamilyTargetId {
        family: plan.family_id.clone(),
        version: TargetVersion::new(1).expect("one is a positive target version"),
    };
    subject_fingerprint(
        &SubjectKey::for_family(&plan.family_id),
        &inputs.pools,
        &inputs.roots,
        &target,
        options,
        &inputs.partitions,
        &inputs.qualification,
        scores,
    )
}

fn family_fingerprint(
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    scores: &ConsistencyScores,
    options: &FitOptions,
) -> Result<String> {
    let native = native_family_fingerprint(plan, member_pools, scores, options)?;
    with_recipe_evidence(&native, plan, member_pools, scores)
}

fn with_recipe_evidence(
    native: &str,
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    scores: &ConsistencyScores,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(native.as_bytes());
    for (_, pool) in member_pools
        .iter()
        .filter(|(_, pool)| pool.look == plan.family)
    {
        for image in pool
            .images
            .iter()
            .filter(|image| image.role == EvidenceRole::Recipe && image.is_eligible())
        {
            hash_fit_image_identity(&mut hash, pool, image, scores)?;
        }
    }
    Ok(db::hex(&hash.finalize()))
}

fn component_native_evidence(
    plans: &[&FamilyPlan],
    member_pools: &[(ScopeMember, LookPool)],
    scores: &ConsistencyScores,
    options: &FitOptions,
) -> Result<Sha256Hex> {
    let mut hash = Sha256::new();
    for plan in plans {
        hash.update(native_family_fingerprint(plan, member_pools, scores, options)?.as_bytes());
    }
    for (_, pool) in member_pools {
        for image in pool
            .images
            .iter()
            .filter(|image| image.role == EvidenceRole::Native && image.is_eligible())
        {
            hash.update(image.credential.reputation.value().to_bits().to_le_bytes());
        }
    }
    Ok(Sha256Hex::from_bytes(hash.finalize().into()))
}

async fn migration_outcome(
    db_pool: &SqlitePool,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    required: u32,
) -> Result<(
    Vec<(UploadBodyId, LookSlug, RefitOutcome)>,
    Vec<TouchedEpoch>,
)> {
    let version = target.version.get();
    let now = now_unix();
    let mut conn = db_pool.acquire().await?;
    model_store::register_subject(
        &mut conn,
        &ModelSubject::SharedFamily {
            family: plan.family_id.clone(),
        },
        now,
    )
    .await?;
    model_store::open_fit_hold(
        &mut conn,
        &SubjectKey::for_family(&plan.family_id),
        1,
        now,
        now,
        &serde_json::json!({
            "reason": "legacy_release_exposure_frame_unknown",
            "message": format!(
                "Release {required} predates the relative exposure gauge; an audited re-anchor and refit is required before version {version}."
            ),
            "pending_version": version,
            "required_release": required,
            "action": "moderator-approved audited re-anchor and refit",
        })
        .to_string(),
    )
    .await?;
    Ok((
        plan.members
            .iter()
            .map(|member| {
                (
                    member.body.clone(),
                    plan.family.clone(),
                    RefitOutcome::MigrationRequired(version),
                )
            })
            .collect(),
        Vec::new(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn fit_pinned(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    target: Option<&FamilyTargetId>,
    member: &ScopeMember,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(RefitOutcome, Vec<TouchedEpoch>)> {
    let subject = ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    }
    .key();
    let observed_pending = {
        let mut conn = db_pool.acquire().await?;
        model_store::pending_generation(&mut conn, &subject).await?
    };
    let Some(target) = target.cloned() else {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!(
                "{} has no published family target to pin",
                plan.family
            )),
            Vec::new(),
        ));
    };
    let observed_anchor = {
        let mut conn = db_pool.acquire().await?;
        if model_store::component_fitted_realization(&mut conn, &subject, &target).await? {
            ack_pending(&mut conn, &subject, observed_pending, now_unix()).await?;
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
        model_store::subject_state(&mut conn, &SubjectKey::for_family(&target.family))
            .await?
            .and_then(|state| state.anchor_revision)
    };
    let snapshot = load_target_snapshot(db_pool, config, &plan.family, target.version).await?;
    if relative_gauge(&snapshot.record).is_none() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::MigrationRequired(target.version.get()),
            Vec::new(),
        ));
    }
    if !db::manifest_exists(db_pool, plan.family.as_str(), target.version.get()).await? {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!("target {} is not published", plan.family)),
            Vec::new(),
        ));
    }
    let transforms = TransformDir::new(&config.transforms);
    if transforms.load_optional(&member.body)?.is_none() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!(
                "no input transform is published for {}",
                member.body
            )),
            Vec::new(),
        ));
    }
    let mut pool = crate::pool::build(
        db_pool,
        config,
        &member.body,
        &plan.family,
        &member.realization,
        &member.scope,
    )
    .await?;
    crate::pool::resolve_contributors(std::slice::from_mut(&mut pool))?;
    if pool.images.is_empty() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!(
                "no eligible evidence for {} on {}",
                plan.family, member.body
            )),
            Vec::new(),
        ));
    }
    let scores = load_consistency_scores(
        db_pool,
        std::slice::from_ref(&(member.clone(), pool.clone())),
    )
    .await?;
    let partition = partition_pool(&pool, &subject)?;
    let training = training_pool(&pool, &partition)?;
    let partitions =
        BTreeMap::from([((member.body.clone(), member.realization.clone()), partition)]);
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let roots = roots::load(&training, &scores)?;
    let weighted = weights::weigh_family(
        std::slice::from_ref(&training),
        &params,
        &roots.weights,
        &scores,
    )?;
    let contributors = weights::contributor_index(&training, &scores);
    // The pinned conditional fit reads its own saved target-bound reference state;
    // this lineage is not written into the common family lineage.
    let participating = BTreeSet::from([(member.body.clone(), member.realization.clone())]);
    let mut lineage = load_lineage(
        db_pool,
        config,
        std::slice::from_ref(&(member.clone(), pool.clone())),
        &participating,
    )
    .await?;
    let component_state = if lineage.qualified {
        None
    } else {
        let mut conn = db_pool.acquire().await?;
        model_store::component_published_body_state(
            &mut conn,
            &member.body,
            pool.transforms.version(),
        )
        .await?
    };
    if let Some(state) = &component_state {
        lineage.gauge = Some(load_saved_gauge(config, state)?);
    }
    if !lineage.authoritative_missing.is_empty() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable("admitted lineage state is not recoverable".to_owned()),
            Vec::new(),
        ));
    }
    let options = fit_options(config);
    let targets = BTreeMap::from([(member.realization.clone(), target.clone())]);
    let mut prepared_modes =
        body_modes_for_members(std::slice::from_ref(&(member.clone(), pool.clone())))?;
    rebind_lineage_modes(&mut lineage, &mut prepared_modes)?;
    let BuiltBodies {
        bodies: bodies_data,
        modes: mut body_modes,
        admitted: _admitted,
        control: control_evidence,
    } = build_bodies(
        std::slice::from_ref(&(member.clone(), pool.clone())),
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &prepared_modes,
        !lineage.qualified,
    )?;
    if bodies_data.is_empty() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!(
                "no native evidence for {} on {}",
                plan.family, member.body
            )),
            Vec::new(),
        ));
    }
    let fingerprint = subject_fingerprint(
        &subject,
        std::slice::from_ref(&training),
        &roots,
        &target,
        &options,
        &partitions,
        &FitQualification::new(None, std::iter::once(member.clone())),
        &scores,
    )?;
    let fingerprint = match &component_state {
        Some(state) => {
            let mut digest = Sha256::new();
            digest.update(fingerprint);
            digest.update(state.version.get().to_le_bytes());
            db::hex(&digest.finalize())
        }
        None => fingerprint,
    };
    drop(training);
    drop(weighted);
    drop(contributors);
    let prior_attempt = {
        let mut conn = db_pool.acquire().await?;
        model_store::fit_attempt(&mut conn, &subject).await?
    };
    if prior_attempt.is_none() && {
        let mut conn = db_pool.acquire().await?;
        model_store::pool_fingerprint(&mut conn, &subject)
            .await?
            .as_deref()
            == Some(fingerprint.as_str())
    } {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((RefitOutcome::Skipped, Vec::new()));
    }
    let mut resume_inventories = BTreeMap::new();
    let mut resume = prior_attempt
        .as_ref()
        .and_then(|attempt| attempt.states.get(REALIZATION_BLOCK))
        .and_then(|checkpoint| {
            serde_json::from_str::<StoredCheckpoint>(checkpoint.as_str())
                .ok()
                .map(|checkpoint| {
                    resume_inventories = checkpoint.inventories;
                    checkpoint.state
                })
        })
        .filter(|state| state.generation.resumable());
    if let Some(state) = &mut resume
        && rebind_hier_state(state, &resume_inventories, &mut prepared_modes).is_err()
    {
        resume = None;
    }
    let mut observed = crate::pool::EvidenceObservation::merge([&pool.observation])?;
    let pin_stage = lineage
        .body_stage
        .get(&member.body)
        .copied()
        .unwrap_or(BodyStateStage::Published);
    // The component's gauge can sit on a body outside this one-body input, so a
    // pinned-family fit holds the body calibration the component fitted.
    let prior_body_state = component_state
        .as_ref()
        .map(|state| state.version)
        .or_else(|| {
            lineage
                .body_state
                .get(&member.body)
                .map(|(version, _, _)| *version)
                .or_else(|| lineage.selected_body_states.get(&member.body).copied())
        });
    let pinned_body = if let Some(version) = prior_body_state {
        let mut conn = db_pool.acquire().await?;
        let mut state = model_store::body_state(&mut conn, &member.body, version).await?;
        if let Some(prior) = &state
            && prior.stage == BodyStateStage::Native
            && pin_stage == BodyStateStage::Published
        {
            state = match published_sibling(&mut conn, prior).await? {
                Some(version) => model_store::body_state(&mut conn, &member.body, version).await?,
                None => None,
            };
        }
        match state {
            None => None,
            Some(state) => {
                let params = read_body_match_params(config, &state)?;
                body_modes
                    .get_mut(&member.body)
                    .and_then(|modes| body_pin_from_params(&params, modes))
            }
        }
    } else {
        None
    };
    if (lineage.qualified || component_state.is_some()) && pinned_body.is_none() {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(
                "pinned body calibration is not recoverable from its immutable body state"
                    .to_owned(),
            ),
            Vec::new(),
        ));
    }
    let projection_published = pinned_body.is_some() && pin_stage == BodyStateStage::Published;
    let body_pin = pinned_body
        .map(|state| {
            let resume = vec![BodyResume {
                id: member.body.clone(),
                state,
            }];
            match pin_stage {
                BodyStateStage::Native => BodyPin::Native(resume),
                BodyStateStage::Published => BodyPin::Published(resume),
            }
        })
        .unwrap_or(BodyPin::Free);
    let prefit_native = prefit_body_dependencies(
        config,
        &[plan],
        std::slice::from_ref(&(member.clone(), pool.clone())),
        snapshot_version,
        &fit_options(config),
        BodyStateStage::Native,
    )?;
    let prefit_published = prefit_body_dependencies(
        config,
        &[plan],
        std::slice::from_ref(&(member.clone(), pool.clone())),
        snapshot_version,
        &fit_options(config),
        BodyStateStage::Published,
    )?;
    let target_version_dependency = DependencyRef::required(
        DependencyKind::FamilyVersion,
        DependencyTarget::family_version(&target),
    );
    let mut all = prefit_native.clone();
    all.extend(prefit_published.iter().cloned());
    all.push(target_version_dependency.clone());
    crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
    let prefit_native_snapshot = observed.snapshot_for(&prefit_native)?;
    let prefit_published_snapshot = observed.snapshot_for(&prefit_published)?;
    let mut hier_options = hier_options(config, &lineage, &bodies_data, resume, body_pin);
    if let Some(revision) = lineage.selected_revisions.get(&member.realization) {
        hier_options.firmware = pinned_firmware(db_pool, config, revision).await?;
    }
    let input = HierInput {
        families: vec![FamilyData::pinned(target.clone(), snapshot.look.clone())],
        bodies: bodies_data,
    };
    log_fit_input(&input);
    let fit = fit_with_checkpoint(&input, &mut hier_options, fit_realizations);
    drop(input);
    let fit = match fit {
        Ok(fit) => fit,
        Err(looklab_fit::FitError::NoImages) => {
            ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
            return Ok((
                RefitOutcome::Unavailable(
                    "no native images remain after partition and eligibility".to_owned(),
                ),
                Vec::new(),
            ));
        }
        Err(looklab_fit::FitError::NoModelErrorEvidence) => {
            let mut conn = db_pool.acquire().await?;
            model_store::record_pool_fingerprint(&mut conn, &subject, &fingerprint, now_unix())
                .await?;
            drop(conn);
            ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
            return Ok((
                RefitOutcome::Unavailable(
                    "missing independent capture groups for held-out model error".to_owned(),
                ),
                Vec::new(),
            ));
        }
        Err(error) => return Err(WorkerError::Fit(error)),
    };
    hier_options.resume = None;
    let now = now_unix();
    log_fit_result(&fit.diagnostics, fit.numerically_publishable());
    if !fit.numerically_publishable() {
        let state = serde_json::to_string(&StoredCheckpoint {
            state: fit.state.clone(),
            inventories: body_modes.clone(),
        })?;
        let mut conn = db_pool.acquire().await?;
        let consecutive = model_store::record_fit_attempt(
            &mut conn,
            &subject,
            REALIZATION_BLOCK,
            Some(&FitCheckpoint::new(state)),
            now,
        )
        .await?;
        if consecutive >= config.max_consecutive_nonconverged {
            model_store::open_fit_hold(
                &mut conn,
                &subject,
                consecutive,
                prior_attempt
                    .as_ref()
                    .map_or(now, |attempt| attempt.started_at),
                now,
                &serde_json::json!({
                    "converged": fit.diagnostics.converged,
                    "evaluations": fit.diagnostics.evaluations,
                    "outer_iterations": fit.diagnostics.outer_iterations,
                    "limitations": fit.diagnostics.limitations,
                })
                .to_string(),
            )
            .await?;
        }
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((RefitOutcome::NotConverged(target.version.get()), Vec::new()));
    }
    {
        let mut conn = db_pool.acquire().await?;
        model_store::clear_fit_attempt(&mut conn, &subject).await?;
        model_store::resolve_fit_hold(&mut conn, &subject).await?;
    }
    let gauge = fit
        .gauges
        .iter()
        .map(|binding| binding.gauge.clone())
        .find(|gauge| gauge.designated.as_str() == member.body.as_str());
    let gauge_value = gauge
        .as_ref()
        .map_or(0.0, |gauge| gauge_value(&fit.bodies, gauge));
    let target_deps = target_dependencies(
        config,
        plan,
        std::slice::from_ref(&(member.clone(), pool.clone())),
        &roots,
        snapshot_version,
        &options,
        &partitions,
        BodyStateStage::Native,
    )?;
    let projection_pool = native_only(&pool);
    let split_deps = {
        let mut dependencies = target_deps.clone();
        dependencies.extend(crate::pool::stage_dependencies(
            std::slice::from_ref(&projection_pool),
            crate::pool::EvidenceStage::Native,
        ));
        dependencies.push(target_version_dependency.clone());
        dependencies.sort();
        dependencies.dedup();
        dependencies
    };
    let mut all = prefit_native.clone();
    all.extend(prefit_published.iter().cloned());
    all.extend(target_deps.iter().cloned());
    all.extend(split_deps.iter().cloned());
    crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
    let split_snapshot = observed.snapshot_for(&split_deps)?;
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let look_artifacts = target_artifact_bindings(&snapshot.document);
    let pinned_bodies = if let Some(state) = component_state {
        Some(BTreeMap::from([(
            member.body.clone(),
            PersistedBody {
                native: None,
                published: state.version,
                gauge: state.pins.gauge.sha256,
                transform_version: pool.transforms.version(),
            },
        )]))
    } else if lineage.qualified && lineage.body_state.contains_key(&member.body) {
        let mut bodies = BTreeMap::new();
        for (body, (version, gauge, transform_version)) in &lineage.body_state {
            let Some(published) = lineage.published_body_state.get(body) else {
                ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
                return Ok((
                    RefitOutcome::Unavailable(format!(
                        "the qualified lineage of {body} has no published-stage body state"
                    )),
                    Vec::new(),
                ));
            };
            bodies.insert(
                body.clone(),
                PersistedBody {
                    native: Some(*version),
                    published: *published,
                    gauge: *gauge,
                    transform_version: *transform_version,
                },
            );
        }
        Some(bodies)
    } else {
        None
    };
    let diagnostic = prepare_diagnostic(
        db_pool,
        config,
        plan,
        &target,
        member,
        snapshot_version,
        pool.transforms.version(),
        now,
    )
    .await?;
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let body_versions: BTreeMap<UploadBodyId, PersistedBody> = match pinned_bodies {
        Some(bodies) => bodies,
        None => {
            persist_body_states(
                &mut tx,
                config,
                plan,
                &fit,
                &body_modes,
                gauge.as_ref(),
                gauge_value,
                snapshot_version,
                &prefit_native,
                &prefit_native_snapshot,
                &prefit_published,
                &prefit_published_snapshot,
                &options,
                now,
            )
            .await?
        }
    };
    let membership = membership(
        &pool,
        &partitions[&(member.body.clone(), member.realization.clone())],
    )?;
    let (native_version, recipe_version) = persist_realization(
        &mut tx,
        config,
        &target,
        member,
        &control_evidence
            .get(&member.realization)
            .cloned()
            .unwrap_or_default(),
        &fit,
        &body_versions,
        &look_artifacts,
        &membership,
        &target_deps,
        &prefit_native,
        &prefit_published,
        safety,
        now,
    )
    .await?;
    let mut touched = Vec::new();
    let mut candidates: Vec<(ModelSubject, ModelVersionId)> = Vec::new();
    if let Some(version) = recipe_version {
        if let Some(published) = body_versions.get(&member.body) {
            touched.push(TouchedEpoch {
                body: member.body.clone(),
                epoch: member.realization.epoch.get(),
                snapshot_version,
                snapshot_root: snapshot_root.to_owned(),
                published_state_version: published.published,
            });
        }
        let candidate = ModelVersionId::BodyRealization {
            realization: looklab_schema::BodyRealizationVersionId {
                realization: member.realization.clone(),
                version,
                target: target.clone(),
            },
        };
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        };
        if safety.accepted() {
            schedule_candidate(&mut tx, &subject, &candidate, now).await?;
            candidates.push((subject, candidate));
        }
    }
    if let Some(version) = native_version {
        let candidate = ModelVersionId::BodyRealization {
            realization: looklab_schema::BodyRealizationVersionId {
                realization: member.realization.clone(),
                version,
                target: target.clone(),
            },
        };
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        };
        if safety.accepted() {
            schedule_candidate(&mut tx, &subject, &candidate, now).await?;
            candidates.push((subject, candidate));
        }
    }
    model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
    if let Some(diagnostic) = diagnostic {
        let body_state = body_versions[&member.body].published;
        persist_diagnostic(&mut tx, config, diagnostic, body_state, now).await?;
    }
    tx.commit().await?;
    for (subject, candidate) in &candidates {
        if matches!(candidate, ModelVersionId::BodyRealization { .. }) {
            let pending = {
                let mut conn = db_pool.acquire().await?;
                model_store::pending_generation(&mut conn, &subject.key()).await?
            };
            select_experimental(
                db_pool,
                ownership,
                &subject.key(),
                candidate,
                &target,
                pending,
                observed_anchor,
                now,
            )
            .await?;
        }
    }
    if let Ok(projection_weighted) = weights::weigh_family(
        std::slice::from_ref(&projection_pool),
        &params,
        &roots.weights,
        &scores,
    ) {
        let projection_contributors =
            weights::family_contributor_index(std::slice::from_ref(&projection_pool), &scores);
        let (state_bodies, state_realizations) = if projection_published {
            (
                &fit.state.published_bodies,
                &fit.state.published_realizations,
            )
        } else {
            (&fit.state.bodies, &fit.state.realizations)
        };
        if let Some(body) = state_bodies.iter().find(|body| body.id == member.body)
            && let Some(realization) = state_realizations.iter().find(|realization| {
                realization.id == member.realization && realization.target == target
            })
        {
            propose_firmware_split(
                db_pool,
                config,
                ownership,
                &pool,
                &target,
                &snapshot.look,
                snapshot.record.output_space,
                &body.state,
                realization.state.clip_k,
                body_modes.get(&member.body),
                &projection_weighted,
                &projection_contributors,
                &split_deps,
                &split_snapshot,
                &options,
            )
            .await;
        }
    } else {
        tracing::warn!(family = %plan.family, "firmware split weighting failed");
    }
    {
        let mut conn = db_pool.acquire().await?;
        ack_pending(&mut conn, &subject, observed_pending, now).await?;
    }
    Ok((
        recipe_version.map_or(RefitOutcome::Held(target.version.get()), |version| {
            RefitOutcome::Published(version.get())
        }),
        touched,
    ))
}

/// The deterministic held-out groups for one subject.
#[must_use]
pub fn assessment_partition(
    subject: &SubjectKey,
    groups: &[EvidenceGroupId],
) -> BTreeSet<EvidenceGroupId> {
    if groups.len() < 2 {
        return BTreeSet::new();
    }
    let mut held_out = BTreeSet::new();
    for group in groups {
        let mut hasher = Sha256::new();
        hasher.update(PARTITION_POLICY.as_bytes());
        hasher.update([0]);
        hasher.update(subject.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(group.as_str().as_bytes());
        if hasher.finalize()[0] % 3 == 0 {
            held_out.insert(group.clone());
        }
    }
    if held_out.len() == groups.len() {
        held_out.clear();
    }
    held_out
}

/// Digest binding a subject's partition and policy into report provenance.
#[must_use]
pub fn partition_policy_digest(
    subject: &SubjectKey,
    assessment: &BTreeSet<EvidenceGroupId>,
) -> Sha256Hex {
    let mut hasher = Sha256::new();
    hasher.update(PARTITION_POLICY.as_bytes());
    hasher.update([0]);
    hasher.update(subject.as_str().as_bytes());
    for group in assessment {
        hasher.update([0]);
        hasher.update(group.as_str().as_bytes());
    }
    Sha256Hex::from_bytes(hasher.finalize().into())
}

/// The re-render group when preparation recorded one, else the image identity.
pub fn evidence_group(image: &PoolImage) -> Result<EvidenceGroupId> {
    let token = match image.samples.header().rerender_group {
        Some(group) => format!("rerender-{}", db::hex(group.as_bytes())),
        None => image.image.id.as_str(),
    };
    Ok(EvidenceGroupId::new(token)?)
}

fn partition_pool(pool: &LookPool, subject: &SubjectKey) -> Result<Partition> {
    let mut groups = BTreeSet::new();
    let mut native_groups = BTreeSet::new();
    for image in &pool.images {
        if image.is_eligible() {
            let group = evidence_group(image)?;
            if image.role == EvidenceRole::Native {
                native_groups.insert(group.clone());
            }
            groups.insert(group);
        }
    }
    let group_list: Vec<_> = groups.iter().cloned().collect();
    let mut assessment = assessment_partition(subject, &group_list);
    assessment.retain(|group| !native_groups.contains(group));
    let native_groups: Vec<_> = native_groups.into_iter().collect();
    assessment.extend(assessment_partition(subject, &native_groups));
    let training_groups: BTreeSet<EvidenceGroupId> = groups
        .into_iter()
        .filter(|group| !assessment.contains(group))
        .collect();
    Ok(Partition {
        assessment,
        training_groups,
    })
}

fn training_pool(pool: &LookPool, partition: &Partition) -> Result<LookPool> {
    let mut images = Vec::new();
    for image in &pool.images {
        if partition.training_groups.contains(&evidence_group(image)?) {
            images.push(image.clone());
        }
    }
    Ok(LookPool {
        body: pool.body.clone(),
        look: pool.look.clone(),
        realization: pool.realization.clone(),
        resources: pool.resources.clone(),
        transforms: pool.transforms.clone(),
        images,
        snapshot_version: pool.snapshot_version,
        data: pool.data.clone(),
        observation: pool.observation.clone(),
    })
}

fn membership(pool: &LookPool, partition: &Partition) -> Result<EvidenceMembership> {
    let mut blobs = Vec::new();
    let mut groups = Vec::new();
    let mut roles: BTreeMap<String, StoredEvidenceRole> = BTreeMap::new();
    for image in &pool.images {
        if !image.is_eligible() {
            continue;
        }
        let group = evidence_group(image)?;
        let role = if partition.assessment.contains(&group) {
            StoredEvidenceRole::Assessment
        } else {
            StoredEvidenceRole::Training
        };
        blobs.push(EvidenceBlob {
            image: ImageRef::new(image.image.id.as_str()).map_err(|error| {
                WorkerError::Data(format!("image id is not an evidence reference: {error}"))
            })?,
            samples_hash: Sha256Hex::from_bytes(image.image.samples_hash),
            role,
        });
        groups.push(model_store::EvidenceGroup { group, role });
        let contribution = image.contribution.id.as_str().to_owned();
        match roles.get(&contribution) {
            Some(StoredEvidenceRole::Training) => {}
            _ => {
                roles.insert(contribution, role);
            }
        }
    }
    groups.sort_by(|left, right| left.group.as_str().cmp(right.group.as_str()));
    groups.dedup_by(|left, right| left.group == right.group);
    blobs.sort_by(|left, right| left.image.as_str().cmp(right.image.as_str()));
    let mut role_rows = Vec::new();
    for (contribution, role) in roles {
        role_rows.push(model_store::EvidenceRoleAssignment {
            contribution: ContributionRef::new(contribution).map_err(|error| {
                WorkerError::Data(format!(
                    "contribution id is not an evidence reference: {error}"
                ))
            })?,
            role,
        });
    }
    Ok(EvidenceMembership {
        blobs,
        groups,
        roles: role_rows,
        evaluated_images: Vec::new(),
        evaluated_contributions: Vec::new(),
    })
}

fn body_modes_for_members(
    members: &[(ScopeMember, LookPool)],
) -> Result<BTreeMap<UploadBodyId, BodyModes>> {
    let mut by_body: BTreeMap<UploadBodyId, Vec<&(ScopeMember, LookPool)>> = BTreeMap::new();
    for entry in members {
        by_body.entry(entry.0.body.clone()).or_default().push(entry);
    }
    let mut modes = BTreeMap::new();
    for (body, entries) in by_body {
        modes.insert(body.clone(), body_modes(&body, &entries)?);
    }
    Ok(modes)
}

struct BuiltBodies {
    bodies: Vec<BodyData>,
    modes: BTreeMap<UploadBodyId, BodyModes>,
    admitted: Vec<AdmittedImage>,
    control: BTreeMap<BodyRealizationId, ControlEvidence>,
}

#[allow(clippy::too_many_arguments)]
fn build_bodies(
    members: &[(ScopeMember, LookPool)],
    weighted: &WeightedFamily,
    contributors: &std::collections::HashMap<looklab_trust::EffectiveContributorId, u32>,
    targets: &BTreeMap<BodyRealizationId, FamilyTargetId>,
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    body_modes_map: &BTreeMap<UploadBodyId, BodyModes>,
    require_observed_wb: bool,
) -> Result<BuiltBodies> {
    let mut by_body: BTreeMap<UploadBodyId, Vec<&(ScopeMember, LookPool)>> = BTreeMap::new();
    for entry in members {
        by_body.entry(entry.0.body.clone()).or_default().push(entry);
    }
    let mut bodies = Vec::new();
    let mut modes_by_body = BTreeMap::new();
    let mut admitted = Vec::new();
    let mut control = BTreeMap::new();
    for (body, entries) in by_body {
        let first = entries
            .first()
            .ok_or_else(|| WorkerError::Data("empty body group".to_owned()))?;
        let transform_version = first.1.transforms.version();
        let transform = first
            .1
            .transforms
            .input_transform(&body, TransformVersion::new(transform_version))?;
        let modes = body_modes_map
            .get(&body)
            .ok_or_else(|| WorkerError::Data("missing WB mode inventory".to_owned()))?
            .clone();
        let mut realizations = Vec::new();
        let mut wb_counts: BTreeMap<WbModeClass, usize> = BTreeMap::new();
        for &(member, pool) in &entries {
            let epoch = pool
                .resources
                .schema
                .epochs
                .iter()
                .find(|epoch| epoch.id == member.realization.epoch.get())
                .ok_or_else(|| {
                    WorkerError::Data(format!(
                        "epoch {} is not in the schema of {body}",
                        member.realization.epoch.get()
                    ))
                })?;
            let partition = partitions
                .get(&(member.body.clone(), member.realization.clone()))
                .ok_or_else(|| WorkerError::Data("missing partition".to_owned()))?;
            let mut entries: BTreeSet<usize> = weighted
                .body_entries(pool)
                .into_iter()
                .map(|entry| entry.0)
                .collect();
            entries.extend(
                weighted
                    .body_entries_native(pool)
                    .into_iter()
                    .map(|entry| entry.0),
            );
            let mut images = Vec::new();
            let mut evidence = ControlEvidence::default();
            let held_out = pool
                .images
                .iter()
                .filter(|image| {
                    evidence_group(image)
                        .is_ok_and(|group| !partition.training_groups.contains(&group))
                })
                .count();
            let (mut unknown_exposure, mut unobserved_wb) = (0usize, 0usize);
            for index in &entries {
                let image = &pool.images[*index];
                if !partition.training_groups.contains(&evidence_group(image)?) {
                    continue;
                }
                let Some(exposure_key) = epoch
                    .exposure_modes
                    .get(image.exposure_mode.0 as usize)
                    .map(|mode| mode.key.clone())
                else {
                    unknown_exposure += 1;
                    continue;
                };
                let Some(exposure_mode) = modes
                    .exposure
                    .iter()
                    .find_map(|(id, key)| (*key == exposure_key).then_some(*id))
                else {
                    unknown_exposure += 1;
                    continue;
                };
                let mut fit = weights::stage_fit_image(pool, weighted, contributors, *index);
                fit.exposure_mode = exposure_mode;
                let wb_mode = match (
                    wb_class(
                        epoch,
                        &image.settings,
                        &modes,
                        image.physical.as_ref().map(|physical| &physical.wb_mode),
                    ),
                    require_observed_wb,
                ) {
                    (Some(class), _) => class,
                    (None, true) => {
                        unobserved_wb += 1;
                        continue;
                    }
                    (None, false) => UNKNOWN_WB_CLASS,
                };
                if fit.intent == ImageIntent::Native && wb_mode != UNKNOWN_WB_CLASS {
                    *wb_counts.entry(wb_mode).or_default() += 1;
                }
                let look_weights = fit.stage_weights.look();
                if crate::pool::is_control_evidence(pool, image)? {
                    match image.role {
                        EvidenceRole::Native => evidence.native.insert(image.image.id),
                        EvidenceRole::Recipe => evidence.recipe.insert(image.image.id),
                    };
                }
                admitted.push(AdmittedImage {
                    image: image.image.id,
                    body: body.clone(),
                    realization: member.realization.clone(),
                    transform: transform_version,
                    contributor: fit.contributor.0,
                    tier: Standing::resolve(
                        image.credential.tier,
                        image.credential.scope.as_ref(),
                        &pool.look,
                        &pool.body,
                    )
                    .tier(),
                    native: fit.intent == ImageIntent::Native,
                    weight: look_weights.map_or(0.0, |weights| weights.trust_weight),
                    duplicates: look_weights.map_or(0, |weights| weights.duplicates),
                });
                images.push(HierImage {
                    image: fit,
                    firmware: FirmwareId::new(
                        body.clone(),
                        ControlEpochId::new(member.realization.epoch.get()),
                        &image.contribution.firmware,
                    )?,
                    wb_mode,
                });
            }
            if images.is_empty() {
                tracing::warn!(
                    body = %member.body,
                    realization = %member.realization.native_sim,
                    pool_images = pool.images.len(),
                    weighted = entries.len(),
                    held_out,
                    unknown_exposure,
                    unobserved_wb,
                    "no image of this realization enters the fit"
                );
                continue;
            }
            let model = if evidence.is_empty() {
                None
            } else {
                let zero = ControlResponseModel::zeroed(
                    &pool.resources.schema,
                    member.realization.epoch.get(),
                    &member.realization.native_sim,
                    1,
                )?;
                control.insert(member.realization.clone(), evidence);
                Some(zero)
            };
            realizations.push(RealizationData {
                id: member.realization.clone(),
                target: targets
                    .get(&member.realization)
                    .cloned()
                    .ok_or_else(|| WorkerError::Data("missing family target".to_owned()))?,
                model,
                images,
                warm: None,
            });
        }
        if realizations.is_empty() {
            continue;
        }
        let (default_mode, default_wb_mode) =
            reference_modes(&first.1.resources.schema, &modes, &wb_counts);
        modes_by_body.insert(body.clone(), modes);
        bodies.push(BodyData {
            id: body.clone(),
            transform,
            default_mode,
            default_wb_mode,
            charts: Vec::new(),
            warm: None,
            realizations,
        });
    }
    Ok(BuiltBodies {
        bodies,
        modes: modes_by_body,
        admitted,
        control,
    })
}

/// The modes a component gauge first designated on this body pins: the schema default
/// exposure mode, and the schema default WB class when images use it, else the most
/// populated WB class ([docs/02 §2.1]).
///
/// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
fn reference_modes(
    schema: &looklab_schema::ControlSchema,
    modes: &BodyModes,
    wb_counts: &BTreeMap<WbModeClass, usize>,
) -> (ExposureModeId, WbModeClass) {
    let epoch = schema.epochs.iter().max_by_key(|epoch| epoch.id);
    let exposure = epoch
        .and_then(Epoch::default_exposure_mode)
        .and_then(|key| {
            modes
                .exposure
                .iter()
                .find_map(|(id, known)| (known == key).then_some(*id))
        })
        .unwrap_or_default();
    let schema_wb = epoch.and_then(|epoch| {
        let mut controls: Vec<&Control> = epoch
            .controls
            .iter()
            .filter(|control| {
                control.kind == ControlType::Enum && control.affects.contains(&Affects::Wb)
            })
            .collect();
        controls.sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
        controls
            .into_iter()
            .find_map(|control| match &control.default {
                looklab_schema::ControlDefault::Enum(value) => {
                    let key = WbModeKey::new(value.as_str()).ok()?;
                    modes
                        .wb
                        .iter()
                        .find_map(|(class, known)| (*known == key).then_some(*class))
                }
                _ => None,
            })
    });
    let wb = schema_wb
        .filter(|class| wb_counts.contains_key(class))
        .or_else(|| {
            wb_counts
                .iter()
                .max_by(|(left, left_count), (right, right_count)| {
                    left_count
                        .cmp(right_count)
                        .then_with(|| modes.wb.get(right).cmp(&modes.wb.get(left)))
                })
                .map(|(class, _)| *class)
        })
        .unwrap_or(UNKNOWN_WB_CLASS);
    (exposure, wb)
}

fn body_modes(body: &UploadBodyId, entries: &[&(ScopeMember, LookPool)]) -> Result<BodyModes> {
    let mut epochs = Vec::new();
    let mut physical = BTreeSet::new();
    for (member, pool) in entries {
        let epoch = pool
            .resources
            .schema
            .epochs
            .iter()
            .find(|epoch| epoch.id == member.realization.epoch.get())
            .ok_or_else(|| {
                WorkerError::Data(format!(
                    "epoch {} is not in the schema of {body}",
                    member.realization.epoch.get()
                ))
            })?;
        epochs.push(epoch);
        physical.extend(physical_wb_modes(pool));
    }
    Ok(mode_maps(&epochs, &physical))
}

fn physical_wb_modes(pool: &LookPool) -> BTreeSet<WbModeKey> {
    pool.images
        .iter()
        .filter_map(|image| {
            image
                .physical
                .as_ref()
                .map(|physical| physical.wb_mode.clone())
        })
        .collect()
}

fn mode_maps(epochs: &[&Epoch], physical: &BTreeSet<WbModeKey>) -> BodyModes {
    let mut exposure_keys = BTreeSet::new();
    let mut wb_key_names: Vec<WbModeKey> = Vec::new();
    for epoch in epochs {
        for mode in &epoch.exposure_modes {
            exposure_keys.insert(mode.key.clone());
        }
        let mut controls: Vec<&Control> = epoch
            .controls
            .iter()
            .filter(|control| {
                control.kind == ControlType::Enum && control.affects.contains(&Affects::Wb)
            })
            .collect();
        controls.sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
        for control in controls {
            if let Some(values) = &control.values {
                for value in values {
                    if let Ok(key) = WbModeKey::new(value.as_str())
                        && !wb_key_names.contains(&key)
                    {
                        wb_key_names.push(key);
                    }
                }
            }
        }
    }
    let mut wb = BTreeMap::new();
    for (index, key) in wb_key_names.into_iter().enumerate() {
        if let Ok(index) = u32::try_from(index + 1) {
            wb.insert(WbModeClass(index), key);
        }
    }
    for key in physical {
        if wb.values().any(|known| known == key) {
            continue;
        }
        let mut class = physical_wb_class(key);
        while wb.contains_key(&class) {
            class = WbModeClass(class.0.wrapping_add(1));
            if class.0 == u32::MAX {
                class = WbModeClass(0x8000_0000);
            }
        }
        wb.insert(class, key.clone());
    }
    let mut exposure = BTreeMap::new();
    for (index, key) in exposure_keys.into_iter().enumerate() {
        if let Ok(index) = u32::try_from(index) {
            exposure.insert(ExposureModeId(index), key);
        }
    }
    BodyModes { exposure, wb }
}

fn physical_wb_class(key: &WbModeKey) -> WbModeClass {
    let digest = Sha256::digest(key.as_str().as_bytes());
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&digest[..4]);
    let value = u32::from_le_bytes(bytes) | 0x8000_0000;
    WbModeClass(if value == u32::MAX {
        u32::MAX - 1
    } else {
        value
    })
}

fn ensure_wb_key(modes: &mut BodyModes, key: &WbModeKey) -> WbModeClass {
    if let Some((class, _)) = modes.wb.iter().find(|(_, known)| *known == key) {
        return *class;
    }
    let mut class = physical_wb_class(key);
    while modes.wb.contains_key(&class) {
        class = WbModeClass(class.0.wrapping_add(1));
        if class.0 == u32::MAX {
            class = WbModeClass(0x8000_0000);
        }
    }
    modes.wb.insert(class, key.clone());
    class
}

fn ensure_exposure_key(modes: &mut BodyModes, key: &ExposureModeKey) -> ExposureModeId {
    if let Some((id, _)) = modes.exposure.iter().find(|(_, known)| *known == key) {
        return *id;
    }
    let digest = Sha256::digest(key.as_str().as_bytes());
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&digest[..4]);
    let mut id = ExposureModeId(u32::from_le_bytes(bytes) | 0x8000_0000);
    while modes.exposure.contains_key(&id) {
        id = ExposureModeId(id.0.wrapping_add(1));
    }
    modes.exposure.insert(id, key.clone());
    id
}

fn rebind_warm(warm: &mut BodyWarmStart, saved: &BodyModes, modes: &mut BodyModes) -> Result<()> {
    for offset in &mut warm.exposure {
        let Some(key) = saved.exposure.get(&offset.mode) else {
            return Err(WorkerError::Data(
                "saved exposure mode has no key in its inventory".to_owned(),
            ));
        };
        offset.mode = ensure_exposure_key(modes, key);
    }
    for (class, _) in &mut warm.wb {
        let Some(key) = saved.wb.get(class) else {
            return Err(WorkerError::Data(
                "saved WB class has no key in its inventory".to_owned(),
            ));
        };
        *class = ensure_wb_key(modes, key);
    }
    Ok(())
}

fn rebind_realization_warm(
    warm: &mut RealizationWarmStart,
    saved: &BodyModes,
    modes: &mut BodyModes,
) -> Result<()> {
    for nuisance in &mut warm.nuisances {
        let Some(key) = saved.exposure.get(&nuisance.exposure_mode) else {
            return Err(WorkerError::Data(
                "saved realization exposure mode has no key in its inventory".to_owned(),
            ));
        };
        nuisance.exposure_mode = ensure_exposure_key(modes, key);
    }
    Ok(())
}

fn rebind_hier_state(
    state: &mut HierState,
    inventories: &BTreeMap<UploadBodyId, BodyModes>,
    modes: &mut BTreeMap<UploadBodyId, BodyModes>,
) -> Result<()> {
    for body in state
        .bodies
        .iter_mut()
        .chain(state.published_bodies.iter_mut())
    {
        let (Some(inventory), Some(modes)) = (inventories.get(&body.id), modes.get_mut(&body.id))
        else {
            return Err(WorkerError::Data(
                "checkpoint body has no saved mode inventory".to_owned(),
            ));
        };
        for key in inventory.exposure.values() {
            ensure_exposure_key(modes, key);
        }
        for key in inventory.wb.values() {
            ensure_wb_key(modes, key);
        }
        rebind_warm(&mut body.state, inventory, modes)?;
    }
    for realization in state
        .realizations
        .iter_mut()
        .chain(state.published_realizations.iter_mut())
    {
        let (Some(inventory), Some(modes)) = (
            inventories.get(&realization.id.body),
            modes.get_mut(&realization.id.body),
        ) else {
            return Err(WorkerError::Data(
                "checkpoint realization has no saved mode inventory".to_owned(),
            ));
        };
        for key in inventory.exposure.values() {
            ensure_exposure_key(modes, key);
        }
        for key in inventory.wb.values() {
            ensure_wb_key(modes, key);
        }
        rebind_realization_warm(&mut realization.state, inventory, modes)?;
    }
    Ok(())
}

fn rebind_lineage_modes(
    lineage: &mut Lineage,
    modes: &mut BTreeMap<UploadBodyId, BodyModes>,
) -> Result<()> {
    if let Some(saved) = &mut lineage.gauge {
        let Some((_, body_modes)) = modes
            .iter_mut()
            .find(|(body, _)| body.as_str() == saved.gauge.designated.as_str())
        else {
            return Ok(());
        };
        // Only the designated modes participate in this fit's gauge.
        let exposure = saved
            .inventory
            .exposure
            .get(&saved.gauge.exposure_mode)
            .ok_or_else(|| {
                WorkerError::Data("saved gauge exposure mode has no inventory key".to_owned())
            })?;
        let wb = saved
            .inventory
            .wb
            .get(&saved.gauge.wb_mode)
            .ok_or_else(|| {
                WorkerError::Data("saved gauge WB class has no inventory key".to_owned())
            })?;
        saved.gauge.exposure_mode = ensure_exposure_key(body_modes, exposure);
        saved.gauge.wb_mode = ensure_wb_key(body_modes, wb);
        saved.inventory = body_modes.clone();
    }
    Ok(())
}

fn wb_class(
    epoch: &Epoch,
    settings: &Settings,
    modes: &BodyModes,
    physical: Option<&WbModeKey>,
) -> Option<WbModeClass> {
    if let Some(key) = physical
        && let Some((class, _)) = modes.wb.iter().find(|(_, known)| *known == key)
    {
        return Some(*class);
    }
    let mut controls: Vec<&Control> = epoch
        .controls
        .iter()
        .filter(|control| {
            control.kind == ControlType::Enum && control.affects.contains(&Affects::Wb)
        })
        .collect();
    controls.sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
    for control in controls {
        let Some(ControlValue::Enum(value)) = settings.get(&control.key) else {
            continue;
        };
        if let Ok(key) = WbModeKey::new(value.as_str())
            && let Some((class, _)) = modes.wb.iter().find(|(_, known)| **known == key)
        {
            return Some(*class);
        }
    }
    None
}

fn fit_options(config: &WorkerConfig) -> FitOptions {
    FitOptions {
        seed: config.seed,
        max_samples_per_image: config.max_samples_per_image,
        sweep_budget: config.sweep_budget.unwrap_or(f64::MAX),
        ..FitOptions::default()
    }
}

fn read_body_match_params(config: &WorkerConfig, state: &BodyStateRecord) -> Result<MatchParams> {
    let bytes = read_blob(config, &state.pins.body_params.sha256)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn body_pin_from_params(params: &MatchParams, modes: &mut BodyModes) -> Option<BodyWarmStart> {
    let delta = Delta6::new(params.transform.delta).ok()?;
    let exposure = params
        .exposure
        .iter()
        .map(|offset| looklab_fit::ExposureOffset {
            mode: ensure_exposure_key(modes, &offset.mode),
            offset: offset.offset,
        })
        .collect();
    let wb = params
        .wb
        .iter()
        .map(|offset| (ensure_wb_key(modes, &offset.mode), [offset.r, offset.b]))
        .collect();
    Some(BodyWarmStart {
        delta,
        exposure,
        wb,
    })
}

fn hier_options(
    config: &WorkerConfig,
    lineage: &Lineage,
    bodies: &[BodyData],
    resume: Option<HierState>,
    body_pin: BodyPin,
) -> HierOptions {
    let body_ids: Vec<UploadBodyId> = bodies.iter().map(|body| body.id.clone()).collect();
    let (gauges, gauge_scopes) = match &lineage.gauge {
        Some(saved)
            if body_ids
                .iter()
                .any(|id| id.as_str() == saved.gauge.designated.as_str()) =>
        {
            (
                vec![saved.gauge.clone()],
                vec![GaugeScope {
                    gauge: saved.gauge.clone(),
                    bodies: body_ids,
                }],
            )
        }
        _ => (Vec::new(), Vec::new()),
    };
    HierOptions {
        fit: fit_options(config),
        gauges,
        gauge_scopes,
        resume,
        body_pin,
        threads: config.fit_threads,
        ..HierOptions::default()
    }
}

/// The latest gauge designation naming one of `bodies` ([docs/02 §2.1]).
///
/// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
async fn component_designation<'a>(
    db_pool: &SqlitePool,
    bodies: impl IntoIterator<Item = &'a UploadBodyId>,
) -> Result<Option<admin::GaugeDesignation>> {
    let bodies: BTreeSet<&UploadBodyId> = bodies.into_iter().collect();
    let mut conn = db_pool.acquire().await?;
    Ok(admin::gauge_designations(&mut conn)
        .await?
        .into_iter()
        .rev()
        .find(|designation| bodies.contains(&designation.reference.body)))
}

/// A family's first release under `designation` re-anchors it when it has a previous release.
fn reanchor_pending(
    designation: Option<&admin::GaugeDesignation>,
    previous: Option<&TargetSnapshot>,
) -> bool {
    match (designation, previous) {
        (Some(designation), Some(previous)) => {
            previous
                .record
                .gauge_designation
                .as_ref()
                .map(|used| used.designation)
                != Some(designation.id)
        }
        _ => false,
    }
}

/// Exposure conversion for the previous Look in the re-anchor gate.
#[derive(Clone, Debug, PartialEq)]
struct GaugeShift {
    /// The new reference's `ξ` in the saved state's gauge.
    delta_xi: f64,
    previous_reference: Option<admin::GaugeReference>,
}

async fn apply_designation(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    designation: &admin::GaugeDesignation,
    lineage: &mut Lineage,
    bodies: &[BodyData],
    modes: &mut BTreeMap<UploadBodyId, BodyModes>,
) -> Result<Option<GaugeShift>> {
    let Some(mut shift) = pin_designation(designation, lineage, bodies, modes)? else {
        return Ok(None);
    };
    let reference = &designation.reference;
    if shift.previous_reference.as_ref() != Some(reference)
        && let Some(version) = lineage.selected_body_states.get(&reference.body)
    {
        let mut conn = db_pool.acquire().await?;
        if let Some(state) = model_store::body_state(&mut conn, &reference.body, *version).await? {
            let native = match state.stage {
                BodyStateStage::Native => Some(state),
                BodyStateStage::Published => native_sibling(&mut conn, &state).await?,
            };
            if let Some(state) = native {
                let params = read_body_match_params(config, &state)?;
                shift.delta_xi = params
                    .exposure
                    .iter()
                    .find(|offset| offset.mode == reference.exposure_mode)
                    .map_or(0.0, |offset| offset.offset);
            }
        }
    }
    Ok(Some(shift))
}

fn pin_designation(
    designation: &admin::GaugeDesignation,
    lineage: &mut Lineage,
    bodies: &[BodyData],
    modes: &mut BTreeMap<UploadBodyId, BodyModes>,
) -> Result<Option<GaugeShift>> {
    let reference = &designation.reference;
    if !bodies.iter().any(|body| body.id == reference.body) {
        return Ok(None);
    }
    let previous = lineage.gauge.take();
    let previous_reference = previous.as_ref().and_then(|saved| {
        Some(admin::GaugeReference {
            body: UploadBodyId::new(saved.gauge.designated.as_str()).ok()?,
            exposure_mode: saved
                .inventory
                .exposure
                .get(&saved.gauge.exposure_mode)?
                .clone(),
            wb_mode: saved.inventory.wb.get(&saved.gauge.wb_mode)?.clone(),
        })
    });
    let body_modes = modes.get_mut(&reference.body).ok_or_else(|| {
        WorkerError::Data("the designated gauge body has no mode inventory".to_owned())
    })?;
    let gauge = ComponentGauge {
        designated: looklab_body::BodyId::new(reference.body.as_str())
            .map_err(|error| WorkerError::Data(format!("{error:?}")))?,
        exposure_mode: ensure_exposure_key(body_modes, &reference.exposure_mode),
        wb_mode: ensure_wb_key(body_modes, &reference.wb_mode),
        anchored_delta: previous.as_ref().map_or_else(
            || bodies.iter().any(BodyData::anchored),
            |saved| saved.gauge.anchored_delta,
        ),
    };
    lineage.gauge = Some(SavedGauge {
        inventory: body_modes.clone(),
        gauge,
    });
    Ok(Some(GaugeShift {
        delta_xi: 0.0,
        previous_reference,
    }))
}

/// A checkpoint fitted under `gauge` holds its reference at exactly 0.
fn resumes_in_gauge(state: &HierState, gauge: &ComponentGauge) -> bool {
    state
        .bodies
        .iter()
        .find(|body| body.id.as_str() == gauge.designated.as_str())
        .is_some_and(|body| {
            body.state
                .exposure
                .iter()
                .all(|offset| offset.mode != gauge.exposure_mode || offset.offset == 0.0)
                && body
                    .state
                    .wb
                    .iter()
                    .all(|(class, value)| *class != gauge.wb_mode || *value == [0.0; 2])
        })
}

/// The checkpoint an unconverged component fit recorded for every one of its families.
fn component_checkpoint(
    attempts: &BTreeMap<LookId, Option<model_store::FitAttempt>>,
) -> Option<StoredCheckpoint> {
    let mut states = attempts.values().map(|attempt| {
        attempt
            .as_ref()
            .and_then(|attempt| attempt.states.get(FAMILY_BLOCK))
            .map(model_store::FitCheckpoint::as_str)
    });
    let first = states.next()??;
    if !states.all(|state| state == Some(first)) {
        return None;
    }
    serde_json::from_str(first).ok()
}

/// Only participating members supply the component gauge.
async fn load_lineage(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    members: &[(ScopeMember, LookPool)],
    participating: &BTreeSet<(UploadBodyId, BodyRealizationId)>,
) -> Result<Lineage> {
    let mut lineage = Lineage::default();
    let mut conn = db_pool.acquire().await?;
    for (member, _) in members {
        let participates =
            participating.contains(&(member.body.clone(), member.realization.clone()));
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        let qualified_revision =
            model_store::current_projections(&mut conn, &subject, ProjectionUse::QualifiedMatch)
                .await?
                .into_iter()
                .filter(|projection| projection.applicability.is_current())
                .find_map(|projection| projection.selected_candidate)
                .and_then(|candidate| match candidate {
                    ModelVersionId::BodyRealization { realization } => Some(
                        looklab_schema::RealizationRevisionId::for_version(&realization),
                    ),
                    ModelVersionId::SharedFamily { .. } => None,
                });
        let (revision, qualified) = if let Some(admission) = &member.admission {
            let ModelVersionId::BodyRealization { realization } = &admission.candidate else {
                lineage
                    .authoritative_missing
                    .insert(member.realization.clone());
                continue;
            };
            (
                looklab_schema::RealizationRevisionId::for_version(realization),
                true,
            )
        } else {
            match qualified_revision {
                Some(revision) => (revision, true),
                None => match selected_revision(&mut conn, &subject).await? {
                    Some(revision) => (revision, false),
                    None => continue,
                },
            }
        };
        let Some(stored) = model_store::realization_revision(&mut conn, &revision).await? else {
            if member.admission.is_some() {
                lineage
                    .authoritative_missing
                    .insert(member.realization.clone());
            }
            continue;
        };
        let state =
            model_store::body_state(&mut conn, &member.body, stored.body_state_version).await?;
        lineage
            .selected_body_states
            .entry(member.body.clone())
            .or_insert(stored.body_state_version);
        lineage
            .selected_revisions
            .insert(member.realization.clone(), revision);
        if qualified {
            lineage.qualified = true;
            if let Some(state) = &state {
                lineage.body_stage.insert(member.body.clone(), state.stage);
                let published = match state.stage {
                    BodyStateStage::Published => Some(state.version),
                    BodyStateStage::Native => published_sibling(&mut conn, state).await?,
                };
                if let Some(published) = published {
                    lineage
                        .published_body_state
                        .insert(member.body.clone(), published);
                }
            }
            lineage.body_state.insert(
                member.body.clone(),
                (
                    stored.body_state_version,
                    stored
                        .artifacts
                        .iter()
                        .find(|artifact| artifact.role == ArtifactRole::Gauge)
                        .map_or(Sha256Hex::from_bytes([0; 32]), |artifact| artifact.sha256),
                    stored.input_transform_version,
                ),
            );
        }
        if member.admission.is_some()
            && (state
                .as_ref()
                .is_none_or(|state| read_body_match_params(config, state).is_err())
                || !stored.artifacts.iter().any(|artifact| {
                    artifact.role == ArtifactRole::RealizationParams
                        && read_blob(config, &artifact.sha256).is_ok()
                }))
        {
            lineage
                .authoritative_missing
                .insert(member.realization.clone());
        }
        if lineage.gauge.is_none()
            && participates
            && let Some(state) = state
        {
            let hash = state.pins.gauge.sha256;
            if let Ok(bytes) = read_blob(config, &hash)
                && let Ok(artifact) = serde_json::from_slice::<GaugeArtifact>(&bytes)
            {
                let inventory = artifact.inventory.clone();
                if inventory.is_none() {
                    lineage
                        .authoritative_missing
                        .insert(member.realization.clone());
                }
                lineage.gauge = Some(SavedGauge {
                    inventory: inventory.unwrap_or_default(),
                    gauge: ComponentGauge {
                        designated: looklab_body::BodyId::new(artifact.designated.as_str())
                            .map_err(|error| WorkerError::Data(format!("{error:?}")))?,
                        exposure_mode: looklab_fit::ExposureModeId(artifact.exposure_mode),
                        wb_mode: WbModeClass(artifact.wb_mode),
                        anchored_delta: artifact.anchored_delta,
                    },
                });
            }
        }
    }
    Ok(lineage)
}

fn load_saved_gauge(config: &WorkerConfig, state: &BodyStateRecord) -> Result<SavedGauge> {
    let artifact: GaugeArtifact =
        serde_json::from_slice(&read_blob(config, &state.pins.gauge.sha256)?)?;
    let inventory = artifact.inventory.ok_or_else(|| {
        WorkerError::Data("component calibration has no gauge inventory".to_owned())
    })?;
    Ok(SavedGauge {
        inventory,
        gauge: ComponentGauge {
            designated: looklab_body::BodyId::new(artifact.designated.as_str())
                .map_err(|error| WorkerError::Data(format!("{error:?}")))?,
            exposure_mode: ExposureModeId(artifact.exposure_mode),
            wb_mode: WbModeClass(artifact.wb_mode),
            anchored_delta: artifact.anchored_delta,
        },
    })
}

async fn pinned_firmware(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    revision: &looklab_schema::RealizationRevisionId,
) -> Result<Vec<(FamilyFirmwareId, [f64; 2])>> {
    let mut conn = db_pool.acquire().await?;
    let artifacts =
        model_store::artifacts(&mut conn, "realization_revision", revision.as_str()).await?;
    drop(conn);
    for artifact in artifacts {
        if artifact.role != ArtifactRole::FitResume {
            continue;
        }
        let bytes = match read_blob(config, &artifact.sha256) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, hash = %artifact.sha256.to_hex(), "missing private fit artifact");
                continue;
            }
        };
        if let Ok(firmware) = decode_fit_firmware(&bytes) {
            return Ok(firmware);
        }
    }
    Ok(Vec::new())
}

pub(crate) fn decode_fit_firmware(
    bytes: &[u8],
) -> serde_json::Result<Vec<(FamilyFirmwareId, [f64; 2])>> {
    Ok(serde_json::from_slice::<PinnedFirmware>(bytes)?
        .state
        .firmware)
}

async fn native_sibling(
    conn: &mut sqlx::SqliteConnection,
    state: &BodyStateRecord,
) -> Result<Option<BodyStateRecord>> {
    Ok(model_store::body_states(conn, Some(&state.body))
        .await?
        .into_iter()
        .filter(|candidate| {
            candidate.stage == BodyStateStage::Native
                && candidate.version < state.version
                && candidate.pins.profile == state.pins.profile
                && candidate.pins.input_transform == state.pins.input_transform
                && candidate.pins.gauge == state.pins.gauge
        })
        .max_by_key(|candidate| candidate.version))
}

/// The published-stage state a component fit wrote beside the native `state`: the first
/// later published state of the body with the same profile, input transform and gauge pins.
async fn published_sibling(
    conn: &mut sqlx::SqliteConnection,
    state: &BodyStateRecord,
) -> Result<Option<BodyStateVersion>> {
    Ok(model_store::body_states(conn, Some(&state.body))
        .await?
        .into_iter()
        .filter(|candidate| {
            candidate.stage == BodyStateStage::Published
                && candidate.version > state.version
                && candidate.pins.profile == state.pins.profile
                && candidate.pins.input_transform == state.pins.input_transform
                && candidate.pins.gauge == state.pins.gauge
        })
        .map(|candidate| candidate.version)
        .min())
}

async fn selected_revision(
    conn: &mut sqlx::SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<looklab_schema::RealizationRevisionId>> {
    let revisions = model_store::realization_revisions(conn, Some(subject)).await?;
    for use_ in [
        ProjectionUse::QualifiedMatch,
        ProjectionUse::ExperimentalMatch,
    ] {
        for projection in model_store::current_projections(conn, subject, use_).await? {
            if !projection.applicability.is_current() {
                continue;
            }
            if let Some(ModelVersionId::BodyRealization { realization }) =
                projection.selected_candidate
            {
                let id = RealizationRevisionId::for_version(&realization);
                if model_store::preferred_realization_revisions(&revisions)
                    .any(|revision| revision.id == id)
                {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(model_store::preferred_realization_revisions(&revisions)
        .filter(|revision| {
            revision.status == RealizationStatus::Candidate && revision.safety.accepted()
        })
        .max_by_key(|revision| (revision.target.version, revision.version))
        .map(|revision| revision.id.clone()))
}

/// The verdicts one fit applies. An admitted member consumes only native
/// images with a verdict from its admitted version. A fit without admitted members also
/// leaves out the diagnostic quarantines of members that have neither an admission nor a
/// current qualified selection.
async fn load_consistency_scores(
    db_pool: &SqlitePool,
    members: &[(ScopeMember, LookPool)],
) -> Result<ConsistencyScores> {
    let mut conn = db_pool.acquire().await?;
    let experimental = !members
        .iter()
        .any(|(member, _)| matches!(member.scope, EvidenceScope::Qualified { .. }));
    let mut scores = ConsistencyScores::new();
    for (member, _) in members {
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        if matches!(member.scope, EvidenceScope::Qualified { .. }) {
            scores.require_verdicts(member.realization.clone());
            if let Some(admission) = &member.admission {
                insert_qualified_verdicts(
                    &mut conn,
                    &subject,
                    None,
                    Some(&admission.candidate),
                    &mut scores,
                )
                .await?;
            }
            continue;
        }
        let selected =
            insert_qualified_verdicts(&mut conn, &subject, None, None, &mut scores).await?;
        if experimental && member.admission.is_none() && !selected {
            for stat in model_store::diagnostic_image_stats(&mut conn, &subject).await? {
                if stat.verdict == model_store::DiagnosticVerdict::Quarantined
                    && let Some(image) = db::ImageId::parse(stat.image.as_str())
                {
                    scores.insert_diagnostic_quarantine(image);
                }
            }
        }
    }
    Ok(scores)
}

/// Whether a consistency job for an admitted member's contribution is queued or running.
async fn admitted_scoring_pending<'a>(
    db_pool: &SqlitePool,
    members: impl IntoIterator<Item = (&'a ScopeMember, &'a LookPool)>,
) -> Result<bool> {
    let contributions: Vec<_> = members
        .into_iter()
        .filter(|(member, _)| matches!(member.scope, EvidenceScope::Qualified { .. }))
        .flat_map(|(_, pool)| pool.contribution_ids())
        .collect();
    if contributions.is_empty() {
        return Ok(false);
    }
    let mut conn = db_pool.acquire().await?;
    crate::consistency::scoring_pending(&mut conn, &contributions).await
}

async fn load_native_qualified_outcomes(
    conn: &mut sqlx::SqliteConnection,
    members: &[(ScopeMember, LookPool)],
) -> Result<ConsistencyScores> {
    let mut scores = ConsistencyScores::new();
    for (member, _) in members {
        let subject = ModelSubject::BodyRealization {
            realization: member.realization.clone(),
        }
        .key();
        insert_qualified_verdicts(
            conn,
            &subject,
            Some(QualificationCapability::NativePrediction),
            None,
            &mut scores,
        )
        .await?;
    }
    Ok(scores)
}

/// Inserts the verdicts of `subject`'s current qualified selections, only those of
/// `candidate` when given. Returns whether `subject` has a current qualified selection.
async fn insert_qualified_verdicts(
    conn: &mut sqlx::SqliteConnection,
    subject: &SubjectKey,
    required_capability: Option<QualificationCapability>,
    candidate: Option<&ModelVersionId>,
    scores: &mut ConsistencyScores,
) -> Result<bool> {
    let projections =
        model_store::current_projections(&mut *conn, subject, ProjectionUse::QualifiedMatch)
            .await?;
    let mut selected = false;
    for projection in projections {
        if !projection.applicability.is_current() {
            continue;
        }
        selected |= projection.selected_candidate.is_some();
        if let Some(required) = required_capability
            && projection.capability != required
        {
            continue;
        }
        if !matches!(
            projection.capability,
            QualificationCapability::NativePrediction | QualificationCapability::ControlsMatching
        ) {
            continue;
        }
        let (Some(report), Some(selected_candidate)) =
            (projection.selected_report, projection.selected_candidate)
        else {
            continue;
        };
        if candidate.is_some_and(|candidate| candidate != &selected_candidate) {
            continue;
        }
        let Some(stored) = model_store::report(&mut *conn, &report).await? else {
            continue;
        };
        if !matches!(stored.report.outcome, AssessmentOutcome::Pass)
            || !model_store::report_applicable(&mut *conn, &report).await?
        {
            continue;
        }
        let stats = model_store::qualified_image_stats(
            &mut *conn,
            subject,
            &selected_candidate,
            &projection.scope_key,
        )
        .await?;
        for stat in stats {
            if let Some(image) = db::ImageId::parse(stat.image.as_str()) {
                scores.insert(image, outcome_of(stat.verdict));
            }
        }
    }
    Ok(selected)
}

fn outcome_of(verdict: model_store::DiagnosticVerdict) -> ImageOutcome {
    match verdict {
        model_store::DiagnosticVerdict::Accepted => ImageOutcome::Accepted,
        model_store::DiagnosticVerdict::DownWeighted => ImageOutcome::DownWeighted,
        model_store::DiagnosticVerdict::Quarantined => ImageOutcome::Quarantined,
    }
}

#[allow(clippy::too_many_arguments)]
async fn select_experimental(
    pool: &SqlitePool,
    ownership: &JobOwnership,
    subject: &SubjectKey,
    candidate: &ModelVersionId,
    target: &FamilyTargetId,
    observed_pending: PendingGeneration,
    expected_anchor: Option<u32>,
    now: i64,
) -> Result<bool> {
    let server_job = ownership.server_id();
    let sources = source_identity::sources().storage();
    let ModelVersionId::BodyRealization { realization } = candidate else {
        return Ok(false);
    };
    let revision = looklab_schema::RealizationRevisionId::for_version(realization);
    let mut conn = pool.acquire().await?;
    let capability = crate::model_assessment::candidate_capability(&mut conn, candidate)
        .await?
        .unwrap_or(QualificationCapability::NativePrediction);
    let Some(stored) = model_store::realization_revision(&mut conn, &revision).await? else {
        return Ok(false);
    };
    if stored.status != RealizationStatus::Candidate {
        return Ok(false);
    }
    if !stored
        .artifacts
        .iter()
        .any(|artifact| artifact.role == ArtifactRole::RealizationParams)
    {
        return Ok(false);
    }
    let dependencies =
        model_store::dependencies(&mut conn, "realization_revision", revision.as_str()).await?;
    let snapshot = model_store::dependency_snapshot(&mut conn, &dependencies).await?;
    let current = model_store::current_projection(
        &mut conn,
        subject,
        ProjectionUse::ExperimentalMatch,
        capability,
        &ScopeKey::all(),
    )
    .await?;
    let current_revision = current.as_ref().and_then(|projection| {
        projection
            .selected_candidate
            .as_ref()
            .and_then(|candidate| match candidate {
                ModelVersionId::BodyRealization { realization } => Some(
                    looklab_schema::RealizationRevisionId::for_version(realization),
                ),
                ModelVersionId::SharedFamily { .. } => None,
            })
    });
    let expected = match &current_revision {
        Some(revision) => ExpectedSelection::Selected(SelectionRef {
            revision,
            report: None,
        }),
        None => ExpectedSelection::Absent,
    };
    let outcome = model_store::select_realization(
        &mut conn,
        &RealizationSelection {
            subject,
            sources: &sources,
            use_: ProjectionUse::ExperimentalMatch,
            capability,
            scope_key: &ScopeKey::all(),
            revision: &revision,
            target,
            report: None,
            supersedes: &[],
            expected,
            expected_anchor,
            lease: lease(ownership, &server_job),
            snapshot: &snapshot,
            observed_pending,
        },
        now,
    )
    .await?;
    match outcome {
        SelectionOutcome::Selected => return Ok(true),
        SelectionOutcome::Stale { actual } => {
            tracing::warn!(?actual, "experimental selection is stale");
        }
        SelectionOutcome::Rejected(rejection) => {
            tracing::warn!(?rejection, "experimental selection was fenced");
        }
    }
    Ok(false)
}

async fn schedule_candidate(
    conn: &mut sqlx::SqliteConnection,
    subject: &ModelSubject,
    candidate: &ModelVersionId,
    now: i64,
) -> Result<()> {
    if let Err(error) =
        crate::model_assessment::enqueue_candidate(conn, subject, candidate, now).await
    {
        tracing::warn!(%error, "assessment scheduling failed");
    }
    Ok(())
}

/// One image the release actually used, reduced to the facts a changelog reports.
#[derive(Debug, Clone)]
struct ChangelogImage {
    image: ImageId,
    /// The fit's internal effective-contributor index (docs/05 §8).
    contributor: u32,
    tier: Tier,
    /// The Look-stage weight the published inputs actually carry.
    weight: f64,
    /// Honest duplicate group size, including the representative.
    duplicates: usize,
}

/// The evidence and input transforms a family fit actually used.
#[derive(Debug, Default, Clone)]
struct ReleaseFacts {
    images: Vec<ChangelogImage>,
    bodies: Vec<(String, u32)>,
    transforms: Vec<(String, u32)>,
}

/// The previous published release a changelog compares against.
#[derive(Debug, Clone)]
struct PreviousRelease {
    version: u32,
    /// The recorded image closure; `None` when the release recorded no images.
    images: Option<BTreeSet<String>>,
}

/// The reference baselines the release gate actually compared against.
///
/// The evidence-lineage predecessor that supplies image additions is not
/// necessarily the gate's previous baseline: a headless restoration has no
/// family head, so the gate's previous baseline is the candidate itself and
/// only an anchor comparison, when a distinct anchor was selected, is real.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct GateComparisons {
    previous: bool,
    anchor: bool,
}

/// One image the published fit actually consumed, with the metadata a release
/// changelog reports.
#[derive(Debug, Clone)]
struct AdmittedImage {
    image: ImageId,
    body: UploadBodyId,
    realization: BodyRealizationId,
    /// Input transform version the body's images were decoded through.
    transform: u32,
    /// The fit's internal effective-contributor index (docs/05 §8).
    contributor: u32,
    /// The credential's standing after its scope is applied to this pool.
    tier: Tier,
    /// Whether the image is native evidence rather than a recipe render.
    native: bool,
    /// The Look-stage weight the publication inputs actually carry.
    weight: f64,
    /// Honest duplicate group size, including the representative.
    duplicates: usize,
}

/// Reduces the images that actually entered the fit to the per-image facts a
/// release changelog reports.
///
/// Duplicate re-renders are already collapsed by the Look weighting; the
/// representative's `duplicates` group size records how many uploads it stands
/// for. Bodies, epochs and transforms come from every image `build_bodies`
/// admitted under this plan's realizations; the per-image facts cover native
/// evidence whose Look-stage weight is positive, with the tier its scope
/// resolved to and the weight the Look stage actually consumed.
fn release_facts(admitted: &[AdmittedImage], members: &[ScopeMember]) -> ReleaseFacts {
    let realizations: BTreeSet<&BodyRealizationId> =
        members.iter().map(|member| &member.realization).collect();
    let mut images = BTreeMap::new();
    let mut bodies = BTreeSet::new();
    let mut transforms = BTreeSet::new();
    for entry in admitted {
        if !realizations.contains(&entry.realization) {
            continue;
        }
        bodies.insert((
            entry.body.as_str().to_owned(),
            entry.realization.epoch.get(),
        ));
        transforms.insert((entry.body.as_str().to_owned(), entry.transform));
        if !entry.native || entry.weight <= 0.0 {
            continue;
        }
        images.insert(
            entry.image,
            ChangelogImage {
                image: entry.image,
                contributor: entry.contributor,
                tier: entry.tier,
                weight: entry.weight,
                duplicates: entry.duplicates,
            },
        );
    }
    ReleaseFacts {
        images: images.into_values().collect(),
        bodies: bodies.into_iter().collect(),
        transforms: transforms.into_iter().collect(),
    }
}

/// The previous published target's recorded image closure.
///
/// A plan without a family head is not necessarily a first release: a clean
/// headless restoration records the restored subject without a head, so the
/// actual preceding published version must be resolved from the accepted
/// versions. `None` means there is no earlier published version. A version
/// whose closure records no image is `Some(None)`: additions cannot be stated
/// without inventing data the earlier release did not record.
async fn previous_release(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
    target: &FamilyTargetId,
    head: Option<u32>,
) -> Result<Option<PreviousRelease>> {
    let version = match head {
        Some(version) => version,
        None => {
            let latest = model_store::accepted_family_versions(conn, Some(family))
                .await?
                .into_iter()
                .filter(|accepted| {
                    accepted.target.version.get() < target.version.get()
                        && !matches!(accepted.status, AcceptedFamilyVersionStatus::Provisional)
                })
                .max_by_key(|accepted| accepted.target.version.get());
            let Some(latest) = latest else {
                return Ok(None);
            };
            latest.target.version.get()
        }
    };
    let Some(version) = TargetVersion::new(version) else {
        return Ok(None);
    };
    let previous_target = FamilyTargetId {
        family: family.clone(),
        version,
    };
    let mut images = closure_images(
        &model_store::dependencies(conn, "family_head", &previous_target.to_key()).await?,
    );
    if images.is_empty()
        && let Some(eligibility) =
            model_store::target_eligibility(conn, &PublishedTargetId::from(&previous_target))
                .await?
    {
        images = closure_images(&eligibility.dependencies);
    }
    Ok(Some(PreviousRelease {
        version: version.get(),
        images: (!images.is_empty()).then_some(images),
    }))
}

fn closure_images(dependencies: &[DependencyRef]) -> BTreeSet<String> {
    dependencies
        .iter()
        .filter(|dependency| dependency.kind == DependencyKind::Image)
        .map(|dependency| dependency.target.as_str().to_owned())
        .collect()
}

fn tier_index(tier: Tier) -> usize {
    match tier {
        Tier::New => 0,
        Tier::Endorsed => 1,
        Tier::Seeder => 2,
    }
}

fn tier_counts(counts: [usize; 3]) -> String {
    format!(
        "new {}, endorsed {}, seeder {}",
        counts[0], counts[1], counts[2]
    )
}

fn root_gate_metric(label: &str, report: &RootGateReport) -> String {
    format!(
        "root vs {label} median ΔE {:.3} (allowance {:.3}), p95 {:.3} (allowance {:.3}), {} probes, {}",
        report.median,
        report.median_allowance,
        report.p95,
        report.p95_allowance,
        report.probes,
        if report.pass { "pass" } else { "FAIL" }
    )
}

fn drift_gate_metric(label: &str, report: &DriftGateReport) -> String {
    format!(
        "drift vs {label} {} gated, {} over bound ({} allowed), {} over ceiling, p95 ratio {:.2} (limit 1.00), {}",
        report.gated,
        report.over_bound.len(),
        report.allowed_over_bound,
        report.over_ceiling.len(),
        report.p95_ratio,
        if report.pass { "pass" } else { "FAIL" }
    )
}

/// The aggregated facts a release changelog reports, before rendering.
struct ChangelogSummary {
    /// Images that received Look weight in the release.
    used: usize,
    used_by_tier: [usize; 3],
    /// Duplicate re-renders collapsed into their representative.
    merged: usize,
    /// Images absent from the previous release's recorded closure. `None` when
    /// there is no previous release or its closure recorded no images.
    added: Option<usize>,
    added_by_tier: [usize; 3],
    /// Effective contributor totals, largest first, ties by internal id.
    contributors: Vec<(u32, f64)>,
}

fn summarize_release(facts: &ReleaseFacts, previous: Option<&PreviousRelease>) -> ChangelogSummary {
    let mut used_by_tier = [0usize; 3];
    let mut added_by_tier = [0usize; 3];
    let mut merged = 0usize;
    let mut added = 0usize;
    let mut additions_unknown = false;
    for image in &facts.images {
        let tier = tier_index(image.tier);
        used_by_tier[tier] += 1;
        merged += image.duplicates.saturating_sub(1);
        match previous {
            None => {
                added += 1;
                added_by_tier[tier] += 1;
            }
            Some(previous) => match &previous.images {
                Some(images) => {
                    if !images.contains(&image.image.as_str()) {
                        added += 1;
                        added_by_tier[tier] += 1;
                    }
                }
                None => additions_unknown = true,
            },
        }
    }
    let mut weights: BTreeMap<u32, f64> = BTreeMap::new();
    for image in &facts.images {
        *weights.entry(image.contributor).or_insert(0.0) += image.weight;
    }
    let mut contributors: Vec<(u32, f64)> = weights.into_iter().collect();
    contributors.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    ChangelogSummary {
        used: facts.images.len(),
        used_by_tier,
        merged,
        added: (!additions_unknown).then_some(added),
        added_by_tier,
        contributors,
    }
}

/// The release changelog docs/05 §8 gate 3 requires: data added by tier,
/// largest contributors by internal id, gate metrics, bodies/epochs and input
/// transform versions. It names no credential, serial, address or sample.
fn release_changelog(
    release: &ReleaseRecord,
    facts: &ReleaseFacts,
    previous: Option<&PreviousRelease>,
    comparisons: GateComparisons,
) -> String {
    let summary = summarize_release(facts, previous);
    let mut lines = vec![format!(
        "Data: {} images used ({}); {} duplicate re-renders merged.",
        summary.used,
        tier_counts(summary.used_by_tier),
        summary.merged
    )];
    match previous {
        None => lines.push(format!(
            "Added: initial release, all {} images are new ({}).",
            summary.used,
            tier_counts(summary.used_by_tier)
        )),
        Some(previous) => match summary.added {
            None => lines.push(format!(
                "Added since version {}: unavailable; the previous release recorded no evidence closure.",
                previous.version
            )),
            Some(added) => lines.push(format!(
                "Added since version {}: {added} images ({}).",
                previous.version,
                tier_counts(summary.added_by_tier)
            )),
        },
    }

    if summary.contributors.is_empty() {
        lines.push("Contributors by weight: none.".to_owned());
    } else {
        let top: Vec<String> = summary
            .contributors
            .iter()
            .take(3)
            .map(|(id, weight)| format!("#{id} {weight:.2}"))
            .collect();
        lines.push(format!(
            "Contributors by weight: {} ({} effective contributors).",
            top.join(", "),
            summary.contributors.len()
        ));
    }

    let gate_state = match &release.gate {
        Some(gate) if gate.passed => "passed",
        Some(_) => "failed",
        None => "no report",
    };
    lines.push(format!(
        "Gates: {gate_state} (anchor version {}, {}).",
        release.anchor,
        if release.converged {
            "converged"
        } else {
            "not converged"
        }
    ));
    if let Some(gate) = &release.gate {
        let mut roots = Vec::new();
        let mut drifts = Vec::new();
        if comparisons.previous {
            roots.push(root_gate_metric("previous", &gate.root_previous));
            drifts.push(drift_gate_metric("previous", &gate.drift_previous));
        }
        if comparisons.anchor {
            roots.push(root_gate_metric("anchor", &gate.root_anchor));
            drifts.push(drift_gate_metric("anchor", &gate.drift_anchor));
        }
        if roots.is_empty() {
            lines.push(
                "Gate comparisons: initial release, no previous or anchor comparison.".to_owned(),
            );
        } else {
            lines.push(format!("Root gate: {}.", roots.join("; ")));
            lines.push(format!("Drift gate: {}.", drifts.join("; ")));
        }
    } else {
        lines.push("Gate comparisons: no release gate report.".to_owned());
    }

    if facts.bodies.is_empty() {
        lines.push("Bodies/epochs: none.".to_owned());
    } else {
        let bodies: Vec<String> = facts
            .bodies
            .iter()
            .map(|(body, epoch)| format!("{body} epoch {epoch}"))
            .collect();
        lines.push(format!("Bodies/epochs: {}.", bodies.join(", ")));
    }
    if facts.transforms.is_empty() {
        lines.push("Input transforms: none.".to_owned());
    } else {
        let transforms: Vec<String> = facts
            .transforms
            .iter()
            .map(|(body, version)| format!("{body} v{version}"))
            .collect();
        lines.push(format!("Input transforms: {}.", transforms.join(", ")));
    }
    lines.join("\n")
}

/// Artifacts bound to a published family target and the family anchor after its selection.
struct PublishedTarget {
    artifacts: Vec<ArtifactBinding>,
    anchor: Option<u32>,
}

#[allow(clippy::too_many_arguments)]
async fn publish_target(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    document: &LookDocument,
    document_bytes: &[u8],
    release: &ReleaseRecord,
    facts: &ReleaseFacts,
    roots: &RootData,
    dependencies: &[DependencyRef],
    weighting_snapshot: &[DependencyGeneration],
    observed_anchor: Option<u32>,
    lease: &JobLease<'_>,
    observed_pending: PendingGeneration,
    safety: CandidateSafety,
    now: i64,
) -> Result<PublishedTarget> {
    let sources = source_identity::sources().storage();
    let look = store_artifact(config, LOOK_ARTIFACT, document_bytes)?;
    let preview_lut = bake_preview_lut(document)
        .map_err(|error| WorkerError::Data(format!("preview LUT: {error}")))?;
    let preview = store_artifact(config, PREVIEW_LUT_ARTIFACT, &preview_lut)?;
    let release_artifact = store_artifact(config, RELEASE_ARTIFACT, &serde_json::to_vec(release)?)?;
    let mut artifacts = vec![look.clone(), preview.clone(), release_artifact];
    let mut bindings = vec![
        ArtifactBinding {
            sha256: Sha256Hex::parse(&look.sha256)
                .map_err(|error| WorkerError::Data(error.to_string()))?,
            role: ArtifactRole::Look,
        },
        ArtifactBinding {
            sha256: Sha256Hex::parse(&preview.sha256)
                .map_err(|error| WorkerError::Data(error.to_string()))?,
            role: ArtifactRole::Preview,
        },
    ];
    if let Some(status) = card_status(document) {
        let card = store_artifact(
            config,
            CARD_ARTIFACT,
            &write_card(
                document,
                &card_meta(&plan.family).with_status(status),
                &CardOptions::default(),
            )?,
        )?;
        bindings.push(ArtifactBinding {
            sha256: Sha256Hex::parse(&card.sha256)
                .map_err(|error| WorkerError::Data(error.to_string()))?,
            role: ArtifactRole::Card,
        });
        artifacts.push(card);
    }
    let status = if roots.weights.rooted {
        admin::VersionStatus::Rooted
    } else {
        admin::VersionStatus::Published
    };
    admin::write_version_manifest_conn(
        conn,
        &plan.family,
        VersionId::new(target.version.get()),
        status,
        &artifacts,
        &roots.admissions,
    )
    .await?;
    let previous = previous_release(
        &mut *conn,
        &plan.family_id,
        target,
        plan.head.as_ref().map(|head| head.target.version.get()),
    )
    .await?;
    let changelog = release_changelog(
        release,
        facts,
        previous.as_ref(),
        GateComparisons {
            previous: plan.head.is_some(),
            anchor: release.anchor != release.version,
        },
    );
    sqlx::query(
        "UPDATE look_versions
         SET status = ?,
             changelog = CASE
                 WHEN changelog IS NULL OR changelog = '' THEN ?
                 ELSE changelog || char(10) || ?
             END
         WHERE look = ? AND version = ? AND status = 'provisional'",
    )
    .bind(status.as_str())
    .bind(&changelog)
    .bind(&changelog)
    .bind(plan.family.as_str())
    .bind(i64::from(target.version.get()))
    .execute(&mut *conn)
    .await?;

    let snapshot = weighting_snapshot.to_vec();
    let eligibility = TargetEligibility {
        id: looklab_schema::EligibilitySnapshotId::from_digest([0; 32]),
        target: PublishedTargetId::from(target),
        basis: TargetBasis::NativeFamily,
        artifacts: bindings,
        base_pin: None,
        support_uncertainty_source: Some(source_identity::sources().evaluator.clone()),
        status: TargetEligibilityStatus::Eligible,
        reasons: Vec::new(),
        dependencies: dependencies.to_vec(),
    };
    model_store::record_target_eligibility(conn, &eligibility, now).await?;

    let expected_anchor = observed_anchor;
    let seed_bodies: Vec<UploadBodyId> = plan
        .members
        .iter()
        .map(|member| member.body.clone())
        .collect();
    let source_limited = plan.kind != PlanKind::Qualified
        || !release.probes.iter().any(|probe| probe.support.supported());
    let outcome = match &plan.head {
        None => {
            model_store::seed_family_target(
                conn,
                &model_store::FamilySeed {
                    family: &plan.family_id,
                    sources: &sources,
                    target,
                    safety,
                    source_limited,
                    seed_bodies: &seed_bodies,
                    dependencies,
                    lease: *lease,
                    snapshot: &snapshot,
                    observed_pending,
                    expected_anchor,
                },
                now,
            )
            .await?
        }
        Some(head) => {
            if plan.kind != PlanKind::Qualified {
                record_seed_cohort(conn, &plan.family_id, &seed_bodies, now).await?;
            }
            model_store::advance_family_head(
                conn,
                &model_store::FamilyAdvance {
                    family: &plan.family_id,
                    sources: &sources,
                    expected: head.target.version,
                    target,
                    safety,
                    source_limited,
                    report: None,
                    dependencies,
                    lease: *lease,
                    snapshot: &snapshot,
                    observed_pending,
                    expected_anchor,
                },
                now,
            )
            .await?
        }
    };
    let anchor = match outcome {
        model_store::FamilySelectionOutcome::Selected => {
            if plan.head.is_none() {
                model_store::set_subject_anchor(
                    conn,
                    &SubjectKey::for_family(&plan.family_id),
                    None,
                    target.version.get(),
                    now,
                )
                .await?;
                Some(target.version.get())
            } else if let Some(gauge) = release
                .gauge_designation
                .as_ref()
                .filter(|gauge| gauge.reanchor.is_some())
            {
                admin::record_gauge_reanchor_conn(
                    conn,
                    gauge.designation,
                    &plan.family,
                    target.version.get(),
                    observed_anchor,
                    now,
                )
                .await?;
                Some(target.version.get())
            } else {
                observed_anchor
            }
        }
        model_store::FamilySelectionOutcome::Stale { actual } => {
            tracing::warn!(
                family = %plan.family,
                ?actual,
                "family head changed during the fit; the candidate stays unselected"
            );
            observed_anchor
        }
        model_store::FamilySelectionOutcome::Rejected(rejection) => {
            tracing::warn!(
                family = %plan.family,
                ?rejection,
                "family head selection was fenced"
            );
            observed_anchor
        }
    };
    Ok(PublishedTarget {
        artifacts: eligibility.artifacts,
        anchor,
    })
}

async fn record_seed_cohort(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
    bodies: &[UploadBodyId],
    now: i64,
) -> Result<()> {
    let members: Vec<CohortMember> = bodies
        .iter()
        .map(|body| CohortMember::Seed { body: body.clone() })
        .collect();
    let mut hasher = Sha256::new();
    for body in bodies {
        hasher.update(body.as_str().as_bytes());
        hasher.update([0]);
    }
    let digest = Sha256Hex::from_bytes(hasher.finalize().into());
    model_store::record_cohort_revision(
        conn,
        family,
        CohortRole::Seed,
        CohortBasis::SeedEvidence,
        digest,
        &members,
        now,
    )
    .await?;
    Ok(())
}

trait FitOutput {
    const ESTIMATOR: RealizationEstimator;

    fn bodies(&self) -> &[BodyParameters];
    fn firmware(&self) -> &[(FamilyFirmwareId, [f64; 2])];
    fn family_firmware(&self, target: &FamilyTargetId) -> Vec<(FirmwareId, [f64; 2])>;
    fn native_body_warm(&self, body: &UploadBodyId) -> Option<BodyWarmStart>;
    fn native_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart>;
    fn published_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart>;
    fn realization(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationParametersView>;
}

struct RealizationParametersView {
    clip_k: f64,
    model: Option<ControlResponseModel>,
    recipe_fitted: bool,
    images: Vec<ImageNuisances>,
}

impl FitOutput for looklab_fit::hierarchical::HierarchicalFit {
    const ESTIMATOR: RealizationEstimator = RealizationEstimator::ComponentJoint;

    fn bodies(&self) -> &[BodyParameters] {
        &self.bodies
    }

    fn firmware(&self) -> &[(FamilyFirmwareId, [f64; 2])] {
        &self.state.firmware
    }

    fn family_firmware(&self, target: &FamilyTargetId) -> Vec<(FirmwareId, [f64; 2])> {
        self.family(target)
            .map(|family| family.firmware.clone())
            .unwrap_or_default()
    }

    fn native_body_warm(&self, body: &UploadBodyId) -> Option<BodyWarmStart> {
        self.body_warm(body)
    }

    fn native_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.realization_warm(id, target)
    }

    fn published_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.published_realization_warm(id, target)
    }

    fn realization(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationParametersView> {
        self.realization(id, target)
            .map(|realization| RealizationParametersView {
                clip_k: realization.clip_k,
                model: realization.model.clone(),
                recipe_fitted: realization.recipe_fitted,
                images: realization.images.clone(),
            })
    }
}

impl FitOutput for looklab_fit::hierarchical::RealizationFit {
    const ESTIMATOR: RealizationEstimator = RealizationEstimator::Conditional;

    fn bodies(&self) -> &[BodyParameters] {
        &self.bodies
    }

    fn firmware(&self) -> &[(FamilyFirmwareId, [f64; 2])] {
        &self.state.firmware
    }

    fn family_firmware(&self, target: &FamilyTargetId) -> Vec<(FirmwareId, [f64; 2])> {
        self.state
            .firmware
            .iter()
            .filter(|(key, _)| key.family.as_str() == target.family.as_str())
            .map(|(key, offset)| (key.firmware.clone(), *offset))
            .collect()
    }

    fn native_body_warm(&self, body: &UploadBodyId) -> Option<BodyWarmStart> {
        self.body_warm(body)
    }

    fn native_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.realization_warm(id, target)
    }

    fn published_realization_warm(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationWarmStart> {
        self.published_realization_warm(id, target)
    }

    fn realization(
        &self,
        id: &BodyRealizationId,
        target: &FamilyTargetId,
    ) -> Option<RealizationParametersView> {
        self.realization(id, target)
            .map(|realization| RealizationParametersView {
                clip_k: realization.clip_k,
                model: realization.model.clone(),
                recipe_fitted: realization.recipe_fitted,
                images: realization.images.clone(),
            })
    }
}

#[allow(clippy::too_many_arguments)]
async fn persist_body_states(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    _plan: &FamilyPlan,
    fit: &impl FitOutput,
    modes: &BTreeMap<UploadBodyId, BodyModes>,
    gauge: Option<&ComponentGauge>,
    gauge_value: f64,
    snapshot_version: u64,
    native_dependencies: &[DependencyRef],
    native_snapshot: &[DependencyGeneration],
    published_dependencies: &[DependencyRef],
    published_snapshot: &[DependencyGeneration],
    options: &FitOptions,
    now: i64,
) -> Result<BTreeMap<UploadBodyId, PersistedBody>> {
    let mut versions = BTreeMap::new();
    if fit.bodies().is_empty() {
        return Ok(versions);
    }
    let gauge = gauge
        .ok_or_else(|| WorkerError::Data("body calibration has no component gauge".to_owned()))?;
    let gauge_modes = modes
        .iter()
        .find(|(body, _)| body.as_str() == gauge.designated.as_str())
        .map(|(_, inventory)| inventory)
        .ok_or_else(|| {
            WorkerError::Data("component gauge has no designated-body inventory".to_owned())
        })?;
    let gauge_artifact = GaugeArtifact {
        designated: UploadBodyId::new(gauge.designated.as_str())
            .map_err(|error| WorkerError::Data(error.to_string()))?,
        exposure_mode: gauge.exposure_mode.0,
        wb_mode: gauge.wb_mode.0,
        inventory: Some(gauge_modes.clone()),
        anchored_delta: gauge.anchored_delta,
        gauge: gauge_value,
        convention: GaugeConvention::Relative,
    };
    let gauge_binding = store_binding(
        config,
        &serde_json::to_vec(&gauge_artifact)?,
        ArtifactRole::Gauge,
    )?;
    let transforms = TransformDir::new(&config.transforms);
    for body in fit.bodies() {
        let Some(modes) = modes.get(&body.id) else {
            continue;
        };
        let native = fit
            .native_body_warm(&body.id)
            .unwrap_or_else(|| BodyWarmStart {
                delta: body.transform.delta(),
                exposure: body.exposure.clone(),
                wb: body.wb.clone(),
            });
        let native_params = match_params(
            &body.id,
            MatchStage::Native,
            &body
                .transform
                .with_delta(native.delta, body.transform.covariance()),
            &native.exposure,
            &native.wb,
            modes,
        )?;
        let published_params = match_params(
            &body.id,
            MatchStage::Published,
            &body.transform,
            &body.exposure,
            &body.wb,
            modes,
        )?;
        let transform_binding = store_binding(
            config,
            &serde_json::to_vec(&body.transform)?,
            ArtifactRole::InputTransform,
        )?;
        let profile_bytes = transforms.snapshot(&body.id)?;
        let profile_hash = Sha256Hex::from_bytes(Sha256::digest(&profile_bytes).into());
        let profile_binding =
            store_binding(config, &profile_bytes, ArtifactRole::CalibrationProfile)?;
        let native_state_dependencies = body_state_dependencies(
            &body.id,
            snapshot_version,
            body.transform.version().get(),
            profile_hash,
            gauge_binding.sha256,
            options,
            native_dependencies,
        );
        let published_state_dependencies = body_state_dependencies(
            &body.id,
            snapshot_version,
            body.transform.version().get(),
            profile_hash,
            gauge_binding.sha256,
            options,
            published_dependencies,
        );
        let native_params = store_binding(
            config,
            &serde_json::to_vec(&native_params)?,
            ArtifactRole::BodyRealizationParams,
        )?;
        let published_params = store_binding(
            config,
            &serde_json::to_vec(&published_params)?,
            ArtifactRole::BodyRealizationParams,
        )?;
        let native_version = reserve_and_insert_body_state(
            conn,
            &body.id,
            BodyStateStage::Native,
            transform_binding,
            native_params,
            gauge_binding,
            profile_binding,
            &native_state_dependencies,
            native_snapshot,
            now,
        )
        .await?;
        let published_version = reserve_and_insert_body_state(
            conn,
            &body.id,
            BodyStateStage::Published,
            transform_binding,
            published_params,
            gauge_binding,
            profile_binding,
            &published_state_dependencies,
            published_snapshot,
            now,
        )
        .await?;
        versions.insert(
            body.id.clone(),
            PersistedBody {
                native: Some(native_version),
                published: published_version,
                gauge: gauge_binding.sha256,
                transform_version: body.transform.version().get(),
            },
        );
    }
    Ok(versions)
}

#[allow(clippy::too_many_arguments)]
async fn reserve_and_insert_body_state(
    conn: &mut sqlx::SqliteConnection,
    body: &UploadBodyId,
    stage: BodyStateStage,
    transform: ArtifactBinding,
    params: ArtifactBinding,
    gauge: ArtifactBinding,
    profile: ArtifactBinding,
    dependencies: &[DependencyRef],
    snapshot: &[DependencyGeneration],
    now: i64,
) -> Result<BodyStateVersion> {
    let version = model_store::reserve_body_state(conn, body, stage, now).await?;
    let record = BodyStateRecord {
        body: body.clone(),
        version,
        stage,
        pins: BodyStatePins {
            profile: Some(profile),
            input_transform: transform,
            body_params: params,
            gauge,
        },
        dependencies: dependencies.to_vec(),
    };
    Ok(model_store::insert_body_state(conn, &record, snapshot, now).await?)
}

fn body_state_dependencies(
    body: &UploadBodyId,
    snapshot_version: u64,
    transform_version: u32,
    profile: Sha256Hex,
    _gauge: Sha256Hex,
    options: &FitOptions,
    target_dependencies: &[DependencyRef],
) -> Vec<DependencyRef> {
    let mut dependencies = target_dependencies.to_vec();
    dependencies.push(DependencyRef::required(
        DependencyKind::Schema,
        DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
            body.clone(),
            snapshot_version,
        )),
    ));
    dependencies.push(DependencyRef::required(
        DependencyKind::Transform,
        DependencyTarget::transform(body, transform_version),
    ));
    if let Ok(id) = ProfileId::new(profile.to_hex()) {
        dependencies.push(DependencyRef::required(
            DependencyKind::Profile,
            DependencyTarget::profile(&id, transform_version),
        ));
    }
    if let Ok(digest) = effective_options_digest(options) {
        dependencies.push(DependencyRef::required(
            DependencyKind::EffectiveOptions,
            DependencyTarget::effective_options(digest),
        ));
    }
    if let Ok(probe_set) = ProbeSetId::new(PROBE_SET) {
        dependencies.push(DependencyRef::required(
            DependencyKind::ProbeSet,
            DependencyTarget::probe_set(&probe_set),
        ));
    }
    dependencies.push(DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_global(),
    ));
    dependencies.push(DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_body(body),
    ));
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

#[allow(clippy::too_many_arguments)]
async fn persist_realization<F: FitOutput>(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    target: &FamilyTargetId,
    member: &ScopeMember,
    control: &ControlEvidence,
    fit: &F,
    body_versions: &BTreeMap<UploadBodyId, PersistedBody>,
    target_artifacts: &[ArtifactBinding],
    membership: &EvidenceMembership,
    dependencies: &[DependencyRef],
    native_stage: &[DependencyRef],
    published_stage: &[DependencyRef],
    safety: CandidateSafety,
    now: i64,
) -> Result<(Option<RealizationVersion>, Option<RealizationVersion>)> {
    let realization = fit
        .realization(&member.realization, target)
        .ok_or_else(|| {
            WorkerError::Data("the fit produced no realization parameters".to_owned())
        })?;
    let persisted = body_versions.get(&member.body).ok_or_else(|| {
        WorkerError::Data("the fit produced no body state for the realization".to_owned())
    })?;
    let native_warm = fit
        .native_realization_warm(&member.realization, target)
        .unwrap_or(RealizationWarmStart {
            clip_k: realization.clip_k,
            nuisances: realization.images.clone(),
            damping: 1e-3,
            response: realization.model.clone(),
            coefficients: Vec::new(),
        });
    let published_warm = fit
        .published_realization_warm(&member.realization, target)
        .unwrap_or(native_warm.clone());
    let (native_crm, native_provenance) = published_control_response(
        native_warm.response.clone(),
        control,
        !control.native.is_empty(),
    );
    let (published_crm, published_provenance) = if realization.recipe_fitted {
        published_control_response(realization.model.clone(), control, !control.is_empty())
    } else {
        published_control_response(
            native_warm.response.clone(),
            control,
            !control.native.is_empty(),
        )
    };
    let family_firmware = fit.family_firmware(target);
    let mut native_edges = dependencies.to_vec();
    native_edges.extend(native_stage.iter().cloned());
    native_edges.sort();
    native_edges.dedup();
    let mut published_edges = dependencies.to_vec();
    published_edges.extend(published_stage.iter().cloned());
    published_edges.sort();
    published_edges.dedup();
    let native_version = persist_one_revision(
        conn,
        config,
        member,
        target,
        RealizationStage::Native,
        F::ESTIMATOR,
        if safety.accepted() {
            RealizationStatus::Candidate
        } else {
            RealizationStatus::Diagnostic
        },
        safety,
        persisted.native.unwrap_or(persisted.published),
        persisted.transform_version,
        persisted.gauge,
        target_artifacts,
        &native_warm,
        native_crm.as_ref(),
        native_provenance.as_ref(),
        fit.firmware(),
        membership,
        &native_edges,
        native_warm.clip_k,
        &family_firmware,
        now,
    )
    .await?;
    let recipe_version = persist_one_revision(
        conn,
        config,
        member,
        target,
        RealizationStage::Recipe,
        F::ESTIMATOR,
        if safety.accepted() {
            RealizationStatus::Candidate
        } else {
            RealizationStatus::Diagnostic
        },
        safety,
        persisted.published,
        persisted.transform_version,
        persisted.gauge,
        target_artifacts,
        &published_warm,
        published_crm.as_ref(),
        published_provenance.as_ref(),
        fit.firmware(),
        membership,
        &published_edges,
        realization.clip_k,
        &family_firmware,
        now,
    )
    .await?;
    Ok((Some(native_version), Some(recipe_version)))
}

#[allow(clippy::too_many_arguments)]
async fn persist_one_revision(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    member: &ScopeMember,
    target: &FamilyTargetId,
    stage: RealizationStage,
    estimator: RealizationEstimator,
    status: RealizationStatus,
    safety: CandidateSafety,
    body_state_version: BodyStateVersion,
    input_transform_version: u32,
    gauge_hash: Sha256Hex,
    target_artifacts: &[ArtifactBinding],
    warm: &RealizationWarmStart,
    crm: Option<&ControlResponseModel>,
    control_response: Option<&ControlResponseProvenance>,
    firmware: &[(FamilyFirmwareId, [f64; 2])],
    membership: &EvidenceMembership,
    dependencies: &[DependencyRef],
    clip_k: f64,
    family_firmware: &[(FirmwareId, [f64; 2])],
    now: i64,
) -> Result<RealizationVersion> {
    let (_, version) =
        model_store::reserve_realization_version(conn, &member.realization, target, now).await?;
    let mut artifacts = target_artifacts.to_vec();
    if let Some(crm) = crm {
        artifacts.push(store_binding(
            config,
            &encode_crm(crm)?,
            ArtifactRole::ControlResponse,
        )?);
    }
    if stage == RealizationStage::Native || crm.is_some() {
        let params = realization_params(target, member, version, crm, clip_k, family_firmware)?;
        if stage == RealizationStage::Native {
            params
                .validate_native()
                .map_err(|error| WorkerError::Data(error.to_owned()))?;
        } else {
            params
                .validate()
                .map_err(|error| WorkerError::Data(error.to_owned()))?;
        }
        artifacts.push(store_binding(
            config,
            &serde_json::to_vec(&params)?,
            ArtifactRole::RealizationParams,
        )?);
    }
    let provenance = StoredFitProvenance {
        crm,
        control_response,
        membership,
        state: StoredFirmware { firmware },
    };
    if stage == RealizationStage::Native {
        artifacts.push(store_binding(
            config,
            &serde_json::to_vec(&NativeFitSummary { clip_k })?,
            ArtifactRole::NativeWarmState,
        )?);
    }
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(&provenance)?,
        ArtifactRole::FitResume,
    )?);
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(membership)?,
        ArtifactRole::EvidenceMembership,
    )?);
    artifacts.push(store_binding(
        config,
        &serde_json::to_vec(&warm.nuisances)?,
        ArtifactRole::ImageNuisance,
    )?);
    let mut edges = dependencies.to_vec();
    if let Ok(gauge) = GaugeId::new(gauge_hash.to_hex()) {
        edges.push(DependencyRef::required(
            DependencyKind::Gauge,
            DependencyTarget::gauge(&gauge),
        ));
    }
    edges.sort();
    edges.dedup();
    let revision = NewRealizationRevision {
        subject: &member.realization,
        version,
        stage,
        estimator,
        target,
        body_state_version,
        input_transform_version,
        realization_params_version: body_state_version.get(),
        control_response_version: crm.map_or(0, |crm| crm.version),
        clip_k: if clip_k.is_finite() && clip_k > 0.0 {
            clip_k
        } else {
            0.03
        },
        status,
        status_reason: None,
        safety,
        artifacts: &artifacts,
        dependencies: &edges,
    };
    Ok(model_store::insert_realization_revision(conn, &revision, now).await?)
}

fn match_params(
    body: &UploadBodyId,
    stage: MatchStage,
    transform: &InputTransform,
    exposure: &[looklab_fit::ExposureOffset],
    wb: &[(WbModeClass, [f64; 2])],
    modes: &BodyModes,
) -> Result<MatchParams> {
    let mut exposure_offsets = Vec::new();
    for offset in exposure {
        if let Some(mode) = modes.exposure.get(&offset.mode) {
            exposure_offsets.push(ExposureModeOffset {
                mode: mode.clone(),
                offset: offset.offset,
            });
        }
    }
    let mut wb_offsets = Vec::new();
    for (class, gains) in wb {
        if let Some(key) = modes.wb.get(class) {
            wb_offsets.push(WbModeOffset {
                mode: key.clone(),
                r: gains[0],
                b: gains[1],
            });
        }
    }
    let params = MatchParams {
        format: MatchParamsFormat::V1,
        stage,
        body: body.clone(),
        transform: MatchTransform {
            version: transform.version().get(),
            camera_to_xyz: transform.at_cct(Cct::D65).0,
            delta: transform.delta().params(),
        },
        exposure: exposure_offsets,
        wb: wb_offsets,
    };
    params
        .validate(body)
        .map_err(|error| WorkerError::Data(error.to_owned()))?;
    Ok(params)
}

fn realization_params(
    target: &FamilyTargetId,
    member: &ScopeMember,
    version: RealizationVersion,
    crm: Option<&ControlResponseModel>,
    clip_k: f64,
    firmware: &[(FirmwareId, [f64; 2])],
) -> Result<MatchRealizationParams> {
    let firmware = firmware
        .iter()
        .filter(|(id, _)| id.body == member.body && id.epoch == member.realization.epoch)
        .map(|(id, offset)| FirmwareOffset {
            firmware: looklab_schema::FirmwareId {
                body: id.body.clone(),
                epoch: id.epoch,
                version: id.version.clone(),
            },
            t_shift: offset[0],
            log_g_shift: offset[1],
        })
        .collect();
    let params = MatchRealizationParams {
        format: MatchParamsFormat::V1,
        realization: looklab_schema::BodyRealizationVersionId {
            realization: member.realization.clone(),
            version,
            target: target.clone(),
        },
        family: target.clone(),
        version: version.get(),
        control_response_version: crm.map_or(0, |crm| crm.version),
        clip_k: if clip_k.is_finite() && clip_k > 0.0 {
            clip_k
        } else {
            0.03
        },
        firmware,
    };
    Ok(params)
}

fn gauge_value(bodies: &[BodyParameters], gauge: &ComponentGauge) -> f64 {
    bodies
        .iter()
        .find(|body| body.id.as_str() == gauge.designated.as_str())
        .and_then(|body| {
            body.exposure
                .iter()
                .find(|offset| offset.mode == gauge.exposure_mode)
        })
        .map_or(0.0, |offset| offset.offset)
}

fn target_artifact_bindings(document: &[u8]) -> Vec<ArtifactBinding> {
    let Ok(hash) = Sha256Hex::parse(&db::hex(&Sha256::digest(document))) else {
        return Vec::new();
    };
    vec![ArtifactBinding {
        sha256: hash,
        role: ArtifactRole::Look,
    }]
}

#[allow(clippy::too_many_arguments)]
fn prefit_body_dependencies(
    _config: &WorkerConfig,
    _plans: &[&FamilyPlan],
    members: &[(ScopeMember, LookPool)],
    _snapshot_version: u64,
    options: &FitOptions,
    stage: BodyStateStage,
) -> Result<Vec<DependencyRef>> {
    let evidence_stage = match stage {
        BodyStateStage::Native => crate::pool::EvidenceStage::Native,
        BodyStateStage::Published => crate::pool::EvidenceStage::Published,
    };
    let mut dependencies =
        crate::pool::stage_dependencies(members.iter().map(|(_, pool)| pool), evidence_stage);
    dependencies.extend(source_identity::sources().dependencies());
    if let Ok(probe_set) = ProbeSetId::new(PROBE_SET) {
        dependencies.push(DependencyRef::required(
            DependencyKind::ProbeSet,
            DependencyTarget::probe_set(&probe_set),
        ));
    }
    if let Ok(digest) = effective_options_digest(options) {
        dependencies.push(DependencyRef::required(
            DependencyKind::EffectiveOptions,
            DependencyTarget::effective_options(digest),
        ));
    }
    dependencies.sort();
    dependencies.dedup();
    Ok(dependencies)
}

fn weighting_dependencies(
    plan: &FamilyPlan,
    members: &[(ScopeMember, LookPool)],
) -> Vec<DependencyRef> {
    let mut dependencies = vec![
        DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_global(),
        ),
        DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_family(&plan.family_id),
        ),
    ];
    let mut bodies: Vec<&UploadBodyId> = members.iter().map(|(member, _)| &member.body).collect();
    bodies.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    bodies.dedup();
    for body in bodies {
        dependencies.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_body(body),
        ));
    }
    dependencies
}

#[allow(clippy::too_many_arguments)]
fn target_dependencies(
    _config: &WorkerConfig,
    plan: &FamilyPlan,
    members: &[(ScopeMember, LookPool)],
    roots: &RootData,
    _snapshot_version: u64,
    options: &FitOptions,
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    stage: BodyStateStage,
) -> Result<Vec<DependencyRef>> {
    let mut dependencies = source_identity::sources().dependencies();
    for (member, pool) in members {
        dependencies.push(DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::published_schema(&PublishedSchemaSnapshot::new(
                member.body.clone(),
                pool.observation.snapshot_version.get(),
            )),
        ));
        dependencies.push(DependencyRef::required(
            DependencyKind::Transform,
            DependencyTarget::transform(&member.body, pool.transforms.version()),
        ));
        dependencies.extend(
            pool.observation
                .dependencies
                .iter()
                .filter(|entry| entry.dependency.kind == DependencyKind::Profile)
                .map(|entry| entry.dependency.clone()),
        );
        for image in &pool.images {
            if !image.is_eligible() {
                continue;
            }
            if stage == BodyStateStage::Native && image.role != EvidenceRole::Native {
                continue;
            }
            let group = evidence_group(image)?;
            if partitions
                .get(&(member.body.clone(), member.realization.clone()))
                .is_some_and(|partition| partition.assessment.contains(&group))
            {
                continue;
            }
            let contribution = ContributionRef::new(image.contribution.id.as_str())
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            dependencies.push(DependencyRef::required(
                DependencyKind::Contribution,
                DependencyTarget::contribution(&contribution),
            ));
            let image_ref = ImageRef::new(image.image.id.as_str())
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            dependencies.push(DependencyRef::required(
                DependencyKind::Image,
                DependencyTarget::image(&image_ref),
            ));
            if let Ok(standing) = StandingRef::new(image.credential.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::Standing,
                    DependencyTarget::standing(&standing),
                ));
            }
            if let Ok(identity) = IdentityResolutionRef::new(image.credential.id.as_str()) {
                dependencies.push(DependencyRef::required(
                    DependencyKind::IdentityResolution,
                    DependencyTarget::identity_resolution(&identity),
                ));
            }
        }
    }
    for admission in &roots.admissions {
        if let Ok(root) = looklab_schema::RootAdmissionRef::new(admission.as_str()) {
            dependencies.push(DependencyRef::required(
                DependencyKind::RootAdmission,
                DependencyTarget::root_admission(&root),
            ));
        }
    }
    if let Ok(probe_set) = ProbeSetId::new(PROBE_SET) {
        dependencies.push(DependencyRef::required(
            DependencyKind::ProbeSet,
            DependencyTarget::probe_set(&probe_set),
        ));
    }
    if let Some(report) = plan.cohort_report {
        dependencies.push(DependencyRef::required(
            DependencyKind::Report,
            DependencyTarget::report(&report),
        ));
    }
    dependencies.push(DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_global(),
    ));
    dependencies.push(DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_family(&plan.family_id),
    ));
    let mut bodies: Vec<&UploadBodyId> = members.iter().map(|(member, _)| &member.body).collect();
    bodies.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    bodies.dedup();
    for body in bodies {
        dependencies.push(DependencyRef::required(
            DependencyKind::RootWeighting,
            DependencyTarget::root_weighting_body(body),
        ));
    }
    if let Ok(digest) = effective_options_digest(options) {
        dependencies.push(DependencyRef::required(
            DependencyKind::EffectiveOptions,
            DependencyTarget::effective_options(digest),
        ));
    }
    let subject = SubjectKey::for_family(&plan.family_id);
    let assessment: BTreeSet<EvidenceGroupId> = partitions
        .values()
        .flat_map(|partition| partition.assessment.iter().cloned())
        .collect();
    dependencies.push(DependencyRef::required(
        DependencyKind::PartitionPolicy,
        DependencyTarget::partition_policy(partition_policy_digest(&subject, &assessment)),
    ));
    dependencies.sort();
    dependencies.dedup();
    Ok(dependencies)
}

fn effective_options_digest(options: &FitOptions) -> Result<Sha256Hex> {
    let mut hasher = Sha256::new();
    hasher.update(format!("{options:?}").as_bytes());
    Ok(Sha256Hex::from_bytes(hasher.finalize().into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FitScopeKind {
    Seed,
    Qualified,
    Experimental,
}

impl FitScopeKind {
    fn of(scope: &EvidenceScope) -> Self {
        match scope {
            EvidenceScope::Seed => Self::Seed,
            EvidenceScope::Qualified { .. } => Self::Qualified,
            EvidenceScope::Experimental => Self::Experimental,
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Seed => 0,
            Self::Qualified => 1,
            Self::Experimental => 2,
        }
    }
}

#[derive(Debug, Clone)]
struct MemberQualification {
    body: UploadBodyId,
    realization: BodyRealizationId,
    scope: FitScopeKind,
    admission: Option<ModelVersionId>,
}

/// The qualification that authorizes a fit, independent of the images carrying it.
#[derive(Debug, Clone, Default)]
struct FitQualification {
    cohort: Option<ModelReportId>,
    members: Vec<MemberQualification>,
}

impl FitQualification {
    fn new(cohort: Option<ModelReportId>, members: impl IntoIterator<Item = ScopeMember>) -> Self {
        let mut members: Vec<MemberQualification> = members
            .into_iter()
            .map(|member| MemberQualification {
                body: member.body,
                realization: member.realization,
                scope: FitScopeKind::of(&member.scope),
                admission: member.admission.map(|binding| binding.candidate),
            })
            .collect();
        members.sort_by(|left, right| {
            (&left.body, &left.realization).cmp(&(&right.body, &right.realization))
        });
        Self { cohort, members }
    }

    fn hash_into(&self, hasher: &mut Sha256) {
        match &self.cohort {
            Some(report) => {
                hasher.update([1]);
                hasher.update(report.to_string().as_bytes());
            }
            None => hasher.update([0]),
        }
        for member in &self.members {
            hasher.update([0]);
            hasher.update(member.body.as_str().as_bytes());
            hasher.update([0]);
            hasher.update(member.realization.epoch.get().to_le_bytes());
            hasher.update(member.realization.native_sim.as_str().as_bytes());
            hasher.update([member.scope.tag()]);
            match &member.admission {
                Some(candidate) => {
                    hasher.update([1]);
                    hasher.update(candidate.candidate_id().as_bytes());
                }
                None => hasher.update([0]),
            }
        }
    }
}

/// `scores` are the verdicts the fit applies; the hash covers what each image's
/// verdict does to the fit, not the verdict store.
#[allow(clippy::too_many_arguments)]
fn subject_fingerprint(
    subject: &SubjectKey,
    pools: &[LookPool],
    roots: &RootData,
    target: &FamilyTargetId,
    options: &FitOptions,
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    qualification: &FitQualification,
    scores: &ConsistencyScores,
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(subject.as_str().as_bytes());
    hasher.update(target.to_key().as_bytes());
    qualification.hash_into(&mut hasher);
    for pool in pools.iter().filter(|pool| !pool.images.is_empty()) {
        hasher.update(pool.snapshot_version.get().to_le_bytes());
        hasher.update(pool.transforms.version().to_le_bytes());
        for image in &pool.images {
            hash_fit_image_identity(&mut hasher, pool, image, scores)?;
        }
    }
    let mut admissions: Vec<&str> = roots
        .admissions
        .iter()
        .map(|admission| admission.as_str())
        .collect();
    admissions.sort_unstable();
    for admission in admissions {
        hasher.update(admission.as_bytes());
        hasher.update([0]);
    }
    hasher.update([u8::from(roots.weights.rooted)]);
    hasher.update(format!("{options:?}").as_bytes());
    hasher.update(source_identity::checkpoint_identity().to_hex().as_bytes());
    for dependency in source_identity::sources().dependencies() {
        hasher.update(dependency.kind.as_str().as_bytes());
        hasher.update(dependency.target.as_str().as_bytes());
    }
    let assessment: BTreeSet<EvidenceGroupId> = partitions
        .values()
        .flat_map(|partition| partition.assessment.iter().cloned())
        .collect();
    hasher.update(
        partition_policy_digest(subject, &assessment)
            .to_hex()
            .as_bytes(),
    );
    Ok(db::hex(&hasher.finalize()))
}

fn hash_fit_image_identity(
    hasher: &mut Sha256,
    pool: &LookPool,
    image: &PoolImage,
    scores: &ConsistencyScores,
) -> Result<()> {
    hasher.update(image.image.id.as_str().as_bytes());
    hasher.update(image.image.samples_hash);
    hasher.update(image.contribution.id.as_str().as_bytes());
    hasher.update(image.contribution.status.as_str().as_bytes());
    hasher.update(image.contribution.intent.as_str().as_bytes());
    hasher.update(format!("{:?}", image.contribution.kind).as_bytes());
    hasher.update(image.contribution.firmware.as_bytes());
    for value in image.transform.0.iter().flatten() {
        hasher.update(value.to_bits().to_le_bytes());
    }
    hasher.update(image.image.meta_json.as_bytes());
    hasher.update([u8::from(scores.excludes(image))]);
    hasher.update(
        scores
            .effective(&image.image.id, image.outcome)
            .map_or("none", ImageOutcome::as_str)
            .as_bytes(),
    );
    hasher.update(image.credential.id.as_str().as_bytes());
    hasher.update(format!("{:?}", image.credential.tier).as_bytes());
    hasher.update(image.contributor.to_string().as_bytes());
    hasher.update(serde_json::to_vec(&image.credential.scope)?);
    hasher.update(serde_json::to_vec(&image.settings)?);
    hasher.update(serde_json::to_vec(&image.setting_source)?);
    hasher.update(image.epoch.to_le_bytes());
    hasher.update(image.exposure_mode.0.to_le_bytes());
    hasher.update(image.realization.epoch.get().to_le_bytes());
    hasher.update(image.realization.native_sim.as_str().as_bytes());
    hasher.update(format!("{:?}", image.role).as_bytes());
    hasher.update(format!("{:?}", image.eligibility).as_bytes());
    if image.is_eligible() {
        for admitted in image.admitted.iter() {
            hasher.update([u8::from(*admitted)]);
        }
    }
    hasher.update([u8::from(crate::pool::is_control_evidence(pool, image)?)]);
    Ok(())
}

fn look_document(
    look: &LookSlug,
    version: u32,
    family: &looklab_fit::hierarchical::FamilyParameters,
    maker: &str,
    provenance: &Provenance,
) -> Result<(LookDocument, Vec<u8>)> {
    let identity = identity(look.as_str(), &format!("{version}.0.0"))?;
    let mut document = LookDocument::from_look(identity, family.look.clone())?;
    document.file.provenance = provenance.clone();
    document.file.rendering = Some(CameraRendering {
        maker: maker.to_owned(),
        name: look.as_str().to_owned(),
    });
    let count = family.probes.probes.len();
    let mut covariance = Vec::with_capacity(count * 9);
    let mut covariance_post = Vec::with_capacity(count * 9);
    let mut bias = Vec::with_capacity(count);
    let mut sigma = Vec::with_capacity(count);
    let mut sigma_post = Vec::with_capacity(count);
    let mut pre_reliable = Vec::with_capacity(count);
    let support = published_support(&family.look, &family.probes);
    let mut density = Vec::with_capacity(count);
    for probe in &family.probes.probes {
        for row in &probe.covariance {
            covariance.extend_from_slice(row);
        }
        for row in &probe.post_covariance {
            covariance_post.extend_from_slice(row);
        }
        bias.push(probe.bias_de);
        sigma.push(probe.sigma_de);
        sigma_post.push(probe.post_sigma_de);
        pre_reliable.push(if probe.pre_clip_reliable { 1.0 } else { 0.0 });
        density.push(probe.density);
    }
    document = document.with_uncertainty(UncertaintyData {
        probe_cov: Some(ProbeCovariance::new(count, covariance)?),
        probe_cov_post: Some(ProbeCovariance::new(count, covariance_post)?),
        probe_bias: Some(ProbeScalars::new(bias)?),
        probe_sigma: Some(ProbeScalars::new(sigma)?),
        probe_sigma_post: Some(ProbeScalars::new(sigma_post)?),
        probe_pre_reliable: Some(ProbeScalars::new(pre_reliable)?),
        support: Some(ProbeScalars::new(support)?),
        density: Some(Density::new(density)?),
    })?;
    let bytes = document.encode()?;
    Ok((document, bytes))
}

fn card_meta(look: &LookSlug) -> CardMeta {
    let short: String = look.as_str().chars().take(27).collect();
    CardMeta::new(look.as_str(), short)
}

fn probe_xyz() -> BTreeMap<ProbeId, looklab_color::Xyz> {
    looklab_model::probes::v1()
        .probes
        .into_iter()
        .map(|probe| (probe.id, probe.xyz))
        .collect()
}

/// Published support bits. A probe outside the Look's renderable domain never publishes support.
fn published_support(look: &Look, probes: &ProbeUncertainty) -> Vec<f64> {
    let xyz = probe_xyz();
    probes
        .ids
        .iter()
        .zip(&probes.probes)
        .map(|(id, probe)| {
            let feasible = xyz
                .get(id)
                .is_some_and(|xyz| checked_appearance(look, *xyz).is_ok());
            if feasible && probe.supported {
                1.0
            } else {
                0.0
            }
        })
        .collect()
}

fn clear_family_support(family: &mut looklab_fit::hierarchical::FamilyParameters) {
    for probe in &mut family.probes.probes {
        probe.supported = false;
        probe.supported_sigma = false;
        probe.supported_density = false;
        probe.supported_clusters = false;
        probe.supported_bias = false;
        probe.supported_evidence = false;
    }
}

fn stored_probes(look: &Look, probes: &ProbeUncertainty) -> Vec<StoredProbe> {
    let xyz = probe_xyz();
    probes
        .ids
        .iter()
        .zip(&probes.probes)
        .map(|(id, probe)| {
            let feasible = xyz
                .get(id)
                .is_some_and(|xyz| checked_appearance(look, *xyz).is_ok());
            StoredProbe {
                id: id.clone(),
                sigma: if feasible { probe.sigma_de } else { f64::MAX },
                sigma_post: if feasible {
                    probe.post_sigma_de
                } else {
                    f64::MAX
                },
                bias_de: probe.bias_de,
                pre_clip_identified: feasible && probe.pre_clip_reliable,
                support: if feasible {
                    TrustProbeSupport {
                        sigma: probe.supported_sigma,
                        density: probe.supported_density,
                        clusters: probe.supported_clusters,
                        bias: probe.supported_bias,
                        evidence: probe.supported_evidence,
                    }
                } else {
                    TrustProbeSupport::default()
                },
            }
        })
        .collect()
}

fn candidate_estimates(
    look: &Look,
    probes: &ProbeUncertainty,
    _output_space: looklab_color::RgbSpace,
) -> VersionProbes {
    let xyz = probe_xyz();
    VersionProbes {
        probes: probes
            .ids
            .iter()
            .zip(&probes.probes)
            .map(|(id, probe)| {
                let feasible = xyz
                    .get(id)
                    .is_some_and(|xyz| checked_appearance(look, *xyz).is_ok());
                TrustProbeEstimate {
                    id: id.clone(),
                    pre_clip: if feasible {
                        probe.ucs.to_array()
                    } else {
                        [f64::NAN; 3]
                    },
                    sigma_pre_clip: if feasible { probe.sigma_de } else { f64::MAX },
                    post_clip: if feasible {
                        probe.post_ucs.to_array()
                    } else {
                        [f64::NAN; 3]
                    },
                    sigma_post_clip: if feasible {
                        probe.post_sigma_de
                    } else {
                        f64::MAX
                    },
                    bias_de: probe.bias_de,
                    pre_clip_identified: feasible && probe.pre_clip_reliable,
                    support: if feasible {
                        TrustProbeSupport {
                            sigma: probe.supported_sigma,
                            density: probe.supported_density,
                            clusters: probe.supported_clusters,
                            bias: probe.supported_bias,
                            evidence: probe.supported_evidence,
                        }
                    } else {
                        TrustProbeSupport::default()
                    },
                }
            })
            .collect(),
    }
}

/// A component family's gate, anchor and published gated union. `reanchor` is the
/// designation whose first release this is.
#[allow(clippy::too_many_arguments)]
async fn family_release_gate(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    params: &TrustParams,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    previous: Option<&TargetSnapshot>,
    candidate: &VersionProbes,
    root_observations: Vec<RootObservation>,
    gauge_value: f64,
    reanchor: Option<&admin::GaugeDesignation>,
    designation: Option<&admin::GaugeDesignation>,
    shift: Option<&GaugeShift>,
) -> Result<(GateReport, u32, GatedUnion, Option<GaugeDesignationUse>)> {
    if let (Some(designation), Some(previous)) = (reanchor, previous) {
        let (gate, published_gated, gauge_use) = reanchor_release(
            params,
            designation,
            shift,
            previous,
            candidate,
            root_observations,
            gauge_value,
        )?;
        return Ok((gate, target.version.get(), published_gated, Some(gauge_use)));
    }
    let previous_probes = match previous {
        Some(snapshot) => stored_estimates(&snapshot.look, &snapshot.record, gauge_value)?,
        None => candidate.clone(),
    };
    let anchor_version = select_anchor(db_pool, &plan.family, target.version).await?;
    let anchor_snapshot = match anchor_version {
        Some(version) => Some(
            load_target_snapshot(
                db_pool,
                config,
                &plan.family,
                TargetVersion::new(version)
                    .ok_or_else(|| WorkerError::Data("anchor target version is zero".to_owned()))?,
            )
            .await?,
        ),
        None => None,
    };
    let anchor_probes = match &anchor_snapshot {
        Some(snapshot) => stored_estimates(&snapshot.look, &snapshot.record, gauge_value)?,
        None => previous_probes.clone(),
    };
    let anchor_id = anchor_snapshot
        .as_ref()
        .map_or(target.version.get(), |snapshot| snapshot.record.version);
    let gated = gated_since_anchor(previous, anchor_id, &anchor_probes);
    let mut published_gated = if anchor_id == target.version.get() {
        GatedUnion::at_anchor(candidate)
    } else {
        gated.clone()
    };
    published_gated.include(candidate);
    let gate = gate_release(
        params,
        &GateInput {
            candidate: candidate.clone(),
            previous: previous_probes,
            anchor: anchor_probes,
            root_observations,
            gated_since_anchor: gated,
        },
    );
    let gauge_use = designation.map(|designation| GaugeDesignationUse {
        designation: designation.id,
        reanchor: None,
    });
    Ok((gate, anchor_id, published_gated, gauge_use))
}

/// The gate of a family's first release under `designation`: the previous release in the
/// new exposure gauge, for root non-regression only.
fn reanchor_release(
    params: &TrustParams,
    designation: &admin::GaugeDesignation,
    shift: Option<&GaugeShift>,
    previous: &TargetSnapshot,
    candidate: &VersionProbes,
    root_observations: Vec<RootObservation>,
    gauge_value: f64,
) -> Result<(GateReport, GatedUnion, GaugeDesignationUse)> {
    let delta_xi = shift.map_or(0.0, |shift| shift.delta_xi);
    let gate = gate_reanchor(
        params,
        &GateInput {
            candidate: candidate.clone(),
            previous: stored_estimates(&previous.look, &previous.record, gauge_value + delta_xi)?,
            anchor: VersionProbes::default(),
            root_observations,
            gated_since_anchor: previous.record.gated_since_anchor.clone(),
        },
    );
    Ok((
        gate,
        GatedUnion::at_anchor(candidate),
        GaugeDesignationUse {
            designation: designation.id,
            reanchor: Some(GaugeReanchor {
                reference: designation.reference.clone(),
                previous_reference: shift.and_then(|shift| shift.previous_reference.clone()),
                previous_version: previous.record.version,
                delta_xi,
            }),
        },
    ))
}

fn gate_failure_json(gate: &GateReport, gauge: Option<&GaugeDesignationUse>) -> Result<String> {
    let mut value = serde_json::to_value(gate)?;
    if let (Some(gauge), serde_json::Value::Object(map)) = (gauge, &mut value) {
        map.insert("gauge_designation".to_owned(), serde_json::to_value(gauge)?);
    }
    Ok(serde_json::to_string(&value)?)
}

fn stored_estimates(look: &Look, record: &ReleaseRecord, gauge: f64) -> Result<VersionProbes> {
    let by_id: BTreeMap<&ProbeId, &StoredProbe> = record
        .probes
        .iter()
        .map(|probe| (&probe.id, probe))
        .collect();
    let reference = relative_gauge(record).ok_or(WorkerError::MigrationRequired {
        version: record.version,
    })?;
    let exposure = ExposureGauge::between(reference, gauge);
    let mut probes = Vec::with_capacity(by_id.len());
    for probe in looklab_model::probes::v1().probes {
        let stored = by_id.get(&probe.id).ok_or_else(|| {
            WorkerError::Data(format!(
                "release {} lacks probe {}",
                record.version,
                probe.id.as_str()
            ))
        })?;
        let input = exposure.apply(probe.xyz);
        let feasible = checked_appearance(look, input).is_ok();
        probes.push(TrustProbeEstimate {
            id: probe.id,
            pre_clip: if feasible {
                look.eval(input).to_array()
            } else {
                [f64::NAN; 3]
            },
            sigma_pre_clip: if feasible { stored.sigma } else { f64::MAX },
            post_clip: if feasible {
                post_clip(look, input, record.output_space, record.clip_k).to_array()
            } else {
                [f64::NAN; 3]
            },
            sigma_post_clip: if feasible {
                stored.sigma_post
            } else {
                f64::MAX
            },
            bias_de: stored.bias_de,
            pre_clip_identified: feasible && stored.pre_clip_identified,
            support: if feasible {
                stored.support
            } else {
                TrustProbeSupport::default()
            },
        });
    }
    Ok(VersionProbes { probes })
}

fn relative_gauge(record: &ReleaseRecord) -> Option<f64> {
    match record.gauge_convention {
        GaugeConvention::Relative => Some(record.gauge),
        GaugeConvention::LegacyAbsoluteHeader => None,
    }
}

fn gated_since_anchor(
    previous: Option<&TargetSnapshot>,
    anchor: u32,
    anchor_probes: &VersionProbes,
) -> GatedUnion {
    match previous {
        Some(snapshot) if snapshot.record.anchor == anchor => {
            snapshot.record.gated_since_anchor.clone()
        }
        _ => GatedUnion::at_anchor(anchor_probes),
    }
}

fn previous_support(record: &ReleaseRecord) -> PreviousSupport {
    PreviousSupport {
        sigma: record
            .probes
            .iter()
            .map(|probe| probe.support.sigma)
            .collect(),
        bias: record
            .probes
            .iter()
            .map(|probe| probe.support.bias)
            .collect(),
    }
}

fn provenance_summary(
    family: &looklab_fit::hierarchical::FamilyParameters,
    members: &[(ScopeMember, LookPool)],
    anchor_version: u32,
    roots: &RootData,
    snapshot_version: u64,
    now: i64,
) -> Result<ProvenanceSummary> {
    let mut prep_versions: Vec<u32> = members
        .iter()
        .flat_map(|(_, pool)| pool.images.iter())
        .map(|image| image.samples.header().prep_version.get())
        .collect();
    prep_versions.sort_unstable();
    prep_versions.dedup();
    let mut bodies = Vec::new();
    for provenance in &family.provenance {
        let pool = members
            .iter()
            .find(|(member, _)| member.realization == provenance.realization)
            .map(|(_, pool)| pool);
        let credentials: BTreeSet<String> = pool
            .map(|pool| {
                pool.images
                    .iter()
                    .map(|image| image.credential.id.as_str().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let images = pool.map_or(0, |pool| {
            pool.images
                .iter()
                .filter(|image| image.role == EvidenceRole::Native && image.is_eligible())
                .count()
        });
        bodies.push(BodyUse {
            body: provenance.body.as_str().to_owned(),
            epochs: vec![provenance.realization.epoch.get()],
            images: u32::try_from(images).unwrap_or(u32::MAX),
            credentials: u32::try_from(credentials.len()).unwrap_or(u32::MAX),
        });
    }
    bodies.sort_by(|left, right| left.body.cmp(&right.body));
    bodies.dedup_by(|left, right| left.body == right.body);
    Ok(ProvenanceSummary {
        bodies,
        root_admissions: roots
            .admissions
            .iter()
            .map(|admission| admission.as_str().to_owned())
            .collect(),
        anchor_version: format!("{anchor_version}.0.0"),
        community_snapshot_version: snapshot_version,
        prep_versions,
        created: rfc3339(now),
        software: format!("looklab-worker {}", env!("CARGO_PKG_VERSION")),
    })
}

fn embedded_provenance(
    family: &looklab_fit::hierarchical::FamilyParameters,
    summary: &ProvenanceSummary,
) -> Provenance {
    let mut bodies: BTreeMap<String, BodyProvenance> = BTreeMap::new();
    for provenance in &family.provenance {
        let body = provenance.body.as_str().to_owned();
        let entry = bodies.entry(body.clone()).or_insert_with(|| {
            let counts = summary.bodies.iter().find(|entry| entry.body == body);
            BodyProvenance {
                body,
                epoch_map_version: 0,
                epochs: Vec::new(),
                input_transform_version: provenance.transform_version.get(),
                realization_params_version: 0,
                control_response_version: provenance.model_version.unwrap_or(0),
                clip_k: provenance.clip_k,
                images: counts.map_or(0, |entry| entry.images),
                credentials: counts.map_or(0, |entry| entry.credentials),
            }
        });
        entry.epochs.push(provenance.realization.epoch.get());
    }
    let mut bodies: Vec<BodyProvenance> = bodies.into_values().collect();
    for body in &mut bodies {
        body.epochs.sort_unstable();
        body.epochs.dedup();
    }
    Provenance {
        bodies,
        root: RootProvenance {
            admissions: summary.root_admissions.clone(),
            anchor_version: summary.anchor_version.clone(),
        },
        base: None,
        needs_rebase: false,
        community_snapshot_version: summary.community_snapshot_version,
        prep_versions: summary.prep_versions.clone(),
        created: summary.created.clone(),
        software: summary.software.clone(),
    }
}

async fn pinned_modes_for_revision(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    stored: &model_store::StoredRealizationRevision,
) -> Result<Option<PinnedModes>> {
    let Some(params_binding) = stored
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::RealizationParams)
    else {
        return Ok(None);
    };
    let params: MatchRealizationParams =
        serde_json::from_slice(&read_blob(config, &params_binding.sha256)?)?;
    let Some(state) =
        model_store::body_state(conn, &stored.subject.body, stored.body_state_version).await?
    else {
        return Ok(None);
    };
    let body_params: MatchParams =
        serde_json::from_slice(&read_blob(config, &state.pins.body_params.sha256)?)?;
    Ok(Some(PinnedModes {
        firmware: params
            .firmware
            .iter()
            .map(|entry| entry.firmware.clone())
            .collect(),
        wb_modes: body_params
            .wb
            .iter()
            .map(|entry| entry.mode.clone())
            .collect(),
    }))
}

pub(crate) async fn pinned_modes_for_candidate(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    candidate: &ModelVersionId,
) -> Result<Option<PinnedModes>> {
    let ModelVersionId::BodyRealization { realization } = candidate else {
        return Ok(None);
    };
    let revision = looklab_schema::RealizationRevisionId::for_version(realization);
    let Some(stored) = model_store::realization_revision(conn, &revision).await? else {
        return Ok(None);
    };
    pinned_modes_for_revision(conn, config, &stored).await
}

async fn load_target_snapshot(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    look: &LookSlug,
    version: TargetVersion,
) -> Result<TargetSnapshot> {
    let version = version.get();
    let artifacts = db::manifest_artifacts(db_pool, look.as_str(), version)
        .await?
        .ok_or_else(|| WorkerError::Data(format!("{} {version} has no manifest", look)))?;
    let document = read_artifact(config, &artifacts, LOOK_ARTIFACT)?;
    let record = read_artifact(config, &artifacts, RELEASE_ARTIFACT)?;
    Ok(TargetSnapshot {
        look: LookDocument::decode(&document)?
            .layers
            .ok_or_else(|| WorkerError::Data(format!("{look} {version} has no layers")))?,
        record: serde_json::from_slice(&record)?,
        document,
    })
}

async fn select_anchor(
    db_pool: &SqlitePool,
    look: &LookSlug,
    current: TargetVersion,
) -> Result<Option<u32>> {
    let family =
        LookId::new(look.as_str()).map_err(|error| WorkerError::Data(error.to_string()))?;
    let subject = SubjectKey::for_family(&family);
    let mut conn = db_pool.acquire().await?;
    let anchor = model_store::subject_state(&mut conn, &subject)
        .await?
        .and_then(|state| state.anchor_revision)
        .filter(|anchor| *anchor < current.get());
    Ok(anchor)
}

fn read_artifact(
    config: &WorkerConfig,
    artifacts: &[ManifestArtifact],
    name: &str,
) -> Result<Vec<u8>> {
    let artifact = artifacts
        .iter()
        .find(|artifact| artifact.name == name)
        .ok_or_else(|| WorkerError::Data(format!("manifest has no `{name}` artifact")))?;
    Ok(std::fs::read(config.blobs.join(&artifact.sha256))?)
}

fn store_blob(config: &WorkerConfig, bytes: &[u8]) -> Result<BlobHash> {
    let store = FsBlobStore::new(config.blobs.as_path()).map_err(blob_error)?;
    let hash = BlobHash::of(bytes);
    store.put(hash, bytes).map_err(blob_error)?;
    Ok(hash)
}

fn blob_error(error: BlobError) -> WorkerError {
    match error {
        BlobError::Io(error) => WorkerError::Io(error),
    }
}

fn store_artifact(config: &WorkerConfig, name: &str, bytes: &[u8]) -> Result<ManifestArtifact> {
    let hash = store_blob(config, bytes)?;
    Ok(ManifestArtifact {
        name: name.to_owned(),
        sha256: hash.to_hex(),
    })
}

fn store_binding(
    config: &WorkerConfig,
    bytes: &[u8],
    role: ArtifactRole,
) -> Result<ArtifactBinding> {
    let hash = store_blob(config, bytes)?;
    Ok(ArtifactBinding {
        sha256: Sha256Hex::parse(&hash.to_hex())
            .map_err(|error| WorkerError::Data(error.to_string()))?,
        role,
    })
}

fn read_blob(config: &WorkerConfig, hash: &Sha256Hex) -> Result<Vec<u8>> {
    Ok(std::fs::read(config.blobs.join(hash.to_hex()))?)
}

fn lease<'a>(ownership: &JobOwnership, job: &'a looklab_server::JobId) -> JobLease<'a> {
    JobLease {
        job,
        attempts: ownership.attempts,
    }
}

async fn register_bundles(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    touched: &[TouchedEpoch],
) -> Result<()> {
    let server_job = ownership.server_id();
    let sources = source_identity::sources().storage();
    let mut seen = BTreeSet::new();
    for entry in touched {
        if !seen.insert((entry.body.clone(), entry.epoch)) {
            continue;
        }
        let recorded = bundle::record_epoch_revision(
            db_pool,
            config,
            entry.snapshot_version,
            &entry.snapshot_root,
            &entry.body,
            entry.epoch,
            entry.published_state_version,
        )
        .await?;
        let Some((id, scope)) = recorded else {
            continue;
        };
        let use_ = match scope {
            looklab_schema::SelectionScope::Qualified => ProjectionUse::QualifiedMatch,
            looklab_schema::SelectionScope::Experimental => ProjectionUse::ExperimentalMatch,
            looklab_schema::SelectionScope::Unassessed => continue,
        };
        let now = now_unix();
        let mut conn = db_pool.acquire().await?;
        let dependencies =
            model_store::dependencies(&mut conn, "bundle_revision", &id.to_hex()).await?;
        let snapshot = model_store::dependency_snapshot(&mut conn, &dependencies).await?;
        let current = model_store::current_bundles(&mut conn).await?;
        let expected = current
            .iter()
            .find(|current| {
                current.body == entry.body && current.epoch == entry.epoch && current.use_ == use_
            })
            .map(|current| current.bundle);
        let outcome = model_store::select_bundle(
            &mut conn,
            &model_store::BundleSelection {
                body: &entry.body,
                epoch: entry.epoch,
                use_,
                id: &id,
                expected: expected.as_ref(),
                lease: lease(ownership, &server_job),
                sources: &sources,
                snapshot: &snapshot,
            },
            now,
        )
        .await?;
        if let model_store::BundleSelectionOutcome::Rejected(rejection) = outcome {
            tracing::warn!(
                body = %entry.body,
                epoch = entry.epoch,
                ?rejection,
                "bundle selection was fenced"
            );
        }
    }
    Ok(())
}

#[derive(Default)]
struct ReputationCounts {
    total: u32,
    accepted: u32,
    quarantined: u32,
    passing_charts: u32,
}

struct ReputationImage<'a> {
    role: EvidenceRole,
    eligible: bool,
    chart: bool,
    contribution: &'a ContributionId,
    credential: &'a CredentialId,
    outcome: Option<ImageOutcome>,
}

fn reputation_counts<'a>(
    images: impl IntoIterator<Item = ReputationImage<'a>>,
) -> BTreeMap<CredentialId, ReputationCounts> {
    let mut counts: BTreeMap<CredentialId, ReputationCounts> = BTreeMap::new();
    let mut chart_pass: BTreeMap<&ContributionId, (&CredentialId, bool)> = BTreeMap::new();
    for image in images {
        if image.role != EvidenceRole::Native || !image.eligible {
            continue;
        }
        let entry = counts.entry(image.credential.clone()).or_default();
        if let Some(outcome) = image.outcome {
            entry.total += 1;
            match outcome {
                ImageOutcome::Accepted => entry.accepted += 1,
                ImageOutcome::DownWeighted => {}
                ImageOutcome::Quarantined => entry.quarantined += 1,
            }
        }
        if image.chart {
            let chart = chart_pass
                .entry(image.contribution)
                .or_insert((image.credential, true));
            if image.outcome != Some(ImageOutcome::Accepted) {
                chart.1 = false;
            }
        }
    }
    for (credential, passed) in chart_pass.into_values() {
        if passed && let Some(entry) = counts.get_mut(credential) {
            entry.passing_charts += 1;
        }
    }
    counts
}

#[allow(clippy::too_many_arguments)]
async fn update_reputation(
    db_pool: &SqlitePool,
    look: &LookSlug,
    version: u32,
    members: &[(ScopeMember, LookPool)],
    previous_created_at: Option<i64>,
    lease: JobLease<'_>,
    sources: &model_store::NumericalSources,
    dependencies: &[DependencyRef],
    snapshot: &[DependencyGeneration],
) -> Result<()> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if !model_store::execution_current(&mut tx, lease, sources, dependencies, snapshot).await? {
        return Ok(());
    }
    let family =
        LookId::new(look.as_str()).map_err(|error| WorkerError::Data(error.to_string()))?;
    let Some(head) = model_store::family_head(&mut tx, &family).await? else {
        return Ok(());
    };
    if head.target.version.get() != version {
        return Ok(());
    }
    let params = TrustParams::default();
    let now = now_unix();
    let days = previous_created_at.map_or(0.0, |created| (now - created).max(0) as f64 / 86_400.0);
    let scores = load_native_qualified_outcomes(&mut tx, members).await?;
    let mut evidence = Vec::new();
    for (_, pool) in members {
        for image in &pool.images {
            evidence.push(ReputationImage {
                role: image.role,
                eligible: image.is_eligible(),
                chart: image.contribution.kind == looklab_upload::ContributionKind::Chart,
                contribution: &image.contribution.id,
                credential: &image.credential.id,
                outcome: scores.get(&image.image.id),
            });
        }
    }
    let counts = reputation_counts(evidence);
    for (credential, counts) in counts {
        if counts.total == 0 {
            continue;
        }
        let id = credential;
        let row: Option<f64> =
            sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
                .bind(id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        let current = Reputation::saturating(row.unwrap_or(0.5));
        let updated = current.updated(
            &params,
            ReputationUpdate {
                accepted_fraction: f64::from(counts.accepted) / f64::from(counts.total),
                deliberate_quarantines: 0,
                automatic_quarantines: counts.quarantined,
                passing_chart_sessions: counts.passing_charts,
                days_elapsed: days,
            },
        );
        db::apply_reputation_once(&mut tx, look.as_str(), version, &id, updated.value(), now)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod cohort_routing_tests {
    use super::*;
    use looklab_schema::{
        AssessedPoint, BodyId as SchemaBodyId, BodyRealizationVersionId, CellId,
        CohortAdmissionRequest, CombinationBasis, DomainId, EnginePrerequisite, FirmwareId,
        MatchParams, MatchParamsFormat, MatchRealizationParams, MatchStage, MatchTransform,
        MetricKey, ModelReport, OutputEncoding, ReportMetrics, ReportProvenance, ReportScope,
        RuleRevision, SettingCombination, SimKey, SourceRef, SupportedMask,
    };

    const FAMILY: &str = "classic-chrome";
    const BODY: &str = "fujifilm/x-t5";
    const SECOND_BODY: &str = "fujifilm/x-t4";
    const SIM: &str = "classic_chrome";
    const FIRMWARE: &str = "1.50";
    const OUT_OF_SCOPE_FIRMWARE: &str = "1.60";
    const DOMAIN: &str = "cross-body-common-support";
    const TRANSFORM: &str = "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
";
    const IN_SCOPE_SETTINGS: &str = r#"[{"key":"color","step":0,"source":"reproduced"},
    {"key":"color_chrome_effect","step":0,"source":"reproduced"},
    {"key":"color_chrome_fx_blue","step":0,"source":"reproduced"},
    {"key":"dynamic_range","step":0,"source":"reproduced"},
    {"key":"highlight_tone","step":0,"source":"reproduced"},
    {"key":"shadow_tone","step":0,"source":"reproduced"},
    {"key":"wb_shift_b","step":0,"source":"reproduced"},
    {"key":"wb_shift_r","step":0,"source":"reproduced"}]"#;

    struct CohortFixture {
        _dir: tempfile::TempDir,
        pool: SqlitePool,
        config: WorkerConfig,
        realization: BodyRealizationId,
        target: FamilyTargetId,
    }

    fn body() -> SchemaBodyId {
        SchemaBodyId::new(BODY).expect("body")
    }

    fn second_body() -> SchemaBodyId {
        SchemaBodyId::new(SECOND_BODY).expect("body")
    }

    fn family() -> LookId {
        LookId::new(FAMILY).expect("family")
    }

    fn realization() -> BodyRealizationId {
        BodyRealizationId {
            body: body(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new(SIM).expect("sim"),
        }
    }

    fn second_realization() -> BodyRealizationId {
        BodyRealizationId {
            body: second_body(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new(SIM).expect("sim"),
        }
    }

    fn target() -> FamilyTargetId {
        FamilyTargetId {
            family: family(),
            version: TargetVersion::new(1).expect("version"),
        }
    }

    async fn fixture() -> CohortFixture {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let transforms = dir.path().join("transforms");
        std::fs::create_dir_all(&transforms).expect("transform dir");
        std::fs::write(transforms.join("fujifilm-x-t5.yaml"), TRANSFORM).expect("transform");
        std::fs::write(transforms.join("fujifilm-x-t4.yaml"), TRANSFORM).expect("transform");
        let mut config = WorkerConfig::new(&db, dir.path().join("blobs"));
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        config.transforms = transforms;
        config.snapshot_dir = dir.path().join("community");
        std::fs::create_dir_all(&config.blobs).expect("blob dir");
        CohortFixture {
            _dir: dir,
            pool,
            config,
            realization: realization(),
            target: target(),
        }
    }

    async fn insert_head(pool: &SqlitePool, source_limited: bool) {
        sqlx::query(
            "INSERT INTO look_versions (id, look, version, status, created_at)
             VALUES ('classic-chrome-1', 'classic-chrome', 1, 'provisional', 0)",
        )
        .execute(pool)
        .await
        .expect("look version");
        sqlx::query(
            "INSERT INTO model_family_heads
             (family, head_version, source_limited, numerical, release_gates, report_id,
              assessed_generation, applicability, invalidated_reason, updated_at)
             VALUES ('classic-chrome', 1, ?, 'passed', 'passed', NULL, 0, 'current', NULL, 0)",
        )
        .bind(if source_limited { 1i64 } else { 0i64 })
        .execute(pool)
        .await
        .expect("family head");
    }

    async fn register_evidence(pool: &SqlitePool, realization: &BodyRealizationId) {
        let mut conn = pool.acquire().await.expect("connection");
        model_store::register_subject(
            &mut conn,
            &ModelSubject::BodyRealization {
                realization: realization.clone(),
            },
            0,
        )
        .await
        .expect("subject");
    }

    async fn record_seed_cohort(pool: &SqlitePool) {
        let mut conn = pool.acquire().await.expect("connection");
        model_store::record_cohort_revision(
            &mut conn,
            &family(),
            CohortRole::Seed,
            CohortBasis::SeedEvidence,
            Sha256Hex::from_bytes([1; 32]),
            &[CohortMember::Seed { body: body() }],
            0,
        )
        .await
        .expect("seed cohort");
    }

    async fn record_admitted_cohort_without_admission(pool: &SqlitePool) {
        let mut conn = pool.acquire().await.expect("connection");
        model_store::record_cohort_revision(
            &mut conn,
            &family(),
            CohortRole::Admitted,
            CohortBasis::CrossBodyAdmission,
            Sha256Hex::from_bytes([2; 32]),
            &[CohortMember::Seed { body: body() }],
            0,
        )
        .await
        .expect("admitted cohort");
    }

    fn store_blob(config: &WorkerConfig, bytes: &[u8]) -> Sha256Hex {
        let hash = Sha256Hex::from_bytes(Sha256::digest(bytes).into());
        std::fs::write(config.blobs.join(hash.to_hex()), bytes).expect("blob");
        hash
    }

    fn store_body_params(config: &WorkerConfig, body: &SchemaBodyId) -> Sha256Hex {
        let params = MatchParams {
            format: MatchParamsFormat::V1,
            stage: MatchStage::Native,
            body: body.clone(),
            transform: MatchTransform {
                version: 1,
                camera_to_xyz: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                delta: [0.0; 6],
            },
            exposure: Vec::new(),
            wb: Vec::new(),
        };
        store_blob(config, &serde_json::to_vec(&params).expect("body params"))
    }

    fn store_realization_params(
        config: &WorkerConfig,
        realization: &BodyRealizationId,
        version: RealizationVersion,
        target: &FamilyTargetId,
    ) -> Sha256Hex {
        let params = MatchRealizationParams {
            format: MatchParamsFormat::V1,
            realization: BodyRealizationVersionId {
                realization: realization.clone(),
                version,
                target: target.clone(),
            },
            family: target.clone(),
            version: 1,
            control_response_version: 1,
            clip_k: 1.0,
            firmware: Vec::new(),
        };
        store_blob(
            config,
            &serde_json::to_vec(&params).expect("realization params"),
        )
    }

    fn engine_prerequisite() -> EnginePrerequisite {
        let mut metrics = ReportMetrics::new();
        metrics.insert(MetricKey::RecoveryRate, 0.9);
        metrics.insert(MetricKey::Coverage, 0.9);
        metrics.insert(MetricKey::AssessedCells, 1.0);
        metrics.insert(MetricKey::SupportedCells, 1.0);
        let mut supported_mask = SupportedMask::new();
        supported_mask.insert(CellId::new("latent-1").expect("cell"));
        EnginePrerequisite {
            engine: SourceRef::new("engine@1").expect("engine"),
            rule_revision: RuleRevision::new("p4.3/1").expect("rule"),
            outcome: AssessmentOutcome::Pass,
            metrics,
            supported_mask,
            limitations: Vec::new(),
        }
    }

    fn neutral_mask() -> SupportedMask {
        let mut mask = SupportedMask::new();
        mask.insert(CellId::new("neutral").expect("cell"));
        mask
    }

    fn scopes_for(mask: &SupportedMask) -> (ReportScope, ReportScope, ReportScope) {
        let cells: Vec<CellId> = mask.iter().cloned().collect();
        let wb_mode = WbModeKey::new("Daylight").expect("wb mode");
        let point = |body: SchemaBodyId| AssessedPoint {
            settings: SettingCombination::new(),
            firmware: Some(FirmwareId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                version: FIRMWARE.parse().expect("firmware"),
            }),
            wb_mode: Some(wb_mode.clone()),
        };
        let scope = |body: SchemaBodyId| ReportScope {
            points: vec![point(body.clone())],
            combination_basis: CombinationBasis::Enumerated,
            defaults_assessed: true,
            output_encoding: OutputEncoding::Srgb,
            colour_cells: cells.clone(),
            exposure_cells: Vec::new(),
            assessed_bodies: vec![body],
            assessed_domain: DomainId::new(DOMAIN).expect("domain"),
        };
        let global = ReportScope {
            points: vec![point(body()), point(second_body())],
            combination_basis: CombinationBasis::Enumerated,
            defaults_assessed: true,
            output_encoding: OutputEncoding::Srgb,
            colour_cells: cells.clone(),
            exposure_cells: Vec::new(),
            assessed_bodies: vec![body(), second_body()],
            assessed_domain: DomainId::new(DOMAIN).expect("domain"),
        };
        (global, scope(body()), scope(second_body()))
    }

    fn pass_report(
        subject: ModelSubject,
        candidate: ModelVersionId,
        capability: QualificationCapability,
        scope: ReportScope,
        supported_mask: SupportedMask,
    ) -> ModelReport {
        let mut metrics = ReportMetrics::new();
        metrics.insert(MetricKey::SupportedCells, supported_mask.len() as f64);
        metrics.insert(MetricKey::AssessedCells, supported_mask.len() as f64);
        metrics.insert(MetricKey::Coverage, 1.0);
        match capability {
            QualificationCapability::NativePrediction => {
                metrics.insert(MetricKey::MedianDe, 1.0);
            }
            QualificationCapability::CrossBodyAdmission => {
                metrics.insert(MetricKey::CrossBodyMedianDisagreementDe, 1.0);
            }
            QualificationCapability::ControlsMatching => {}
        }
        ModelReport {
            subject,
            candidate,
            capability,
            scope,
            provenance: ReportProvenance {
                rule_revision: RuleRevision::new("rule/1").expect("rule"),
                fitter: SourceRef::new("fit@1").expect("fitter"),
                evaluator: SourceRef::new("evaluator@1").expect("evaluator"),
                model: SourceRef::new("model@1").expect("model"),
                probe_set: ProbeSetId::new("v1").expect("probes"),
                effective_options: Sha256Hex::from_bytes([0; 32]),
                partition_policy: Sha256Hex::from_bytes([1; 32]),
                assessment_seeds: vec![1],
            },
            outcome: AssessmentOutcome::Pass,
            metrics,
            supported_mask,
            limitations: Vec::new(),
            evidence_requests: Vec::new(),
        }
    }

    fn saved_firmware(body: &SchemaBodyId) -> FamilyFirmwareId {
        FamilyFirmwareId {
            family: family(),
            firmware: looklab_fit::FirmwareId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                version: FIRMWARE.parse().expect("firmware"),
            },
        }
    }

    fn gauge_artifact(body: &SchemaBodyId) -> GaugeArtifact {
        let mut inventory = BodyModes::default();
        inventory.exposure.insert(
            ExposureModeId(0),
            ExposureModeKey::new("dr100").expect("exposure mode"),
        );
        inventory
            .wb
            .insert(WbModeClass(0), WbModeKey::new("Daylight").expect("wb mode"));
        GaugeArtifact {
            designated: body.clone(),
            exposure_mode: 0,
            wb_mode: 0,
            inventory: Some(inventory),
            anchored_delta: false,
            gauge: 1.0,
            convention: GaugeConvention::Relative,
        }
    }

    async fn record_admission(fixture: &CohortFixture) -> ModelReportId {
        record_admission_with_mask(fixture, neutral_mask()).await
    }

    async fn record_admission_with_mask(
        fixture: &CohortFixture,
        mask: SupportedMask,
    ) -> ModelReportId {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let (global, first, second) = scopes_for(&mask);
        let members = [
            (body(), fixture.realization.clone(), first),
            (second_body(), second_realization(), second),
        ];
        let mut admitted = Vec::new();
        for (body, realization, scope) in members {
            let state_version =
                model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 0)
                    .await
                    .expect("body state");
            let body_params = store_body_params(&fixture.config, &body);
            let gauge = store_binding(
                &fixture.config,
                &serde_json::to_vec(&gauge_artifact(&body)).expect("gauge artifact"),
                ArtifactRole::Gauge,
            )
            .expect("gauge binding");
            model_store::insert_body_state(
                &mut conn,
                &BodyStateRecord {
                    body: body.clone(),
                    version: state_version,
                    stage: BodyStateStage::Native,
                    pins: BodyStatePins {
                        profile: None,
                        input_transform: ArtifactBinding {
                            sha256: Sha256Hex::from_bytes([5; 32]),
                            role: ArtifactRole::InputTransform,
                        },
                        body_params: ArtifactBinding {
                            sha256: body_params,
                            role: ArtifactRole::BodyRealizationParams,
                        },
                        gauge,
                    },
                    dependencies: Vec::new(),
                },
                &[],
                0,
            )
            .await
            .expect("body state insert");
            let (_, version) = model_store::reserve_realization_version(
                &mut conn,
                &realization,
                &fixture.target,
                0,
            )
            .await
            .expect("reservation");
            let params =
                store_realization_params(&fixture.config, &realization, version, &fixture.target);
            let provenance = store_binding(
                &fixture.config,
                &serde_json::to_vec(&StoredFitProvenance {
                    crm: None,
                    control_response: None,
                    membership: &EvidenceMembership::default(),
                    state: StoredFirmware {
                        firmware: &[(saved_firmware(&body), [0.1, 0.01])],
                    },
                })
                .expect("provenance"),
                ArtifactRole::FitResume,
            )
            .expect("provenance binding");
            model_store::insert_realization_revision(
                &mut conn,
                &NewRealizationRevision {
                    subject: &realization,
                    version,
                    stage: RealizationStage::Native,
                    estimator: RealizationEstimator::Conditional,
                    target: &fixture.target,
                    body_state_version: state_version,
                    input_transform_version: 1,
                    realization_params_version: 1,
                    control_response_version: 1,
                    clip_k: 1.0,
                    status: RealizationStatus::Candidate,
                    status_reason: None,
                    safety: CandidateSafety {
                        numerical: SafetyCheck::Passed,
                        release_gates: SafetyCheck::Passed,
                    },
                    artifacts: &[
                        ArtifactBinding {
                            sha256: params,
                            role: ArtifactRole::RealizationParams,
                        },
                        provenance,
                    ],
                    dependencies: &[],
                },
                0,
            )
            .await
            .expect("realization revision");
            let report = pass_report(
                ModelSubject::BodyRealization {
                    realization: realization.clone(),
                },
                ModelVersionId::BodyRealization {
                    realization: BodyRealizationVersionId {
                        realization: realization.clone(),
                        version,
                        target: fixture.target.clone(),
                    },
                },
                QualificationCapability::NativePrediction,
                scope.clone(),
                mask.clone(),
            );
            let report = model_store::insert_report(
                &mut conn,
                &report,
                &[],
                &[],
                &EvidenceMembership::default(),
                0,
            )
            .await
            .expect("member report");
            admitted.push(CohortMember::Admitted {
                realization: BodyRealizationVersionId {
                    realization,
                    version,
                    target: fixture.target.clone(),
                },
                report,
                scope: Box::new(scope),
                supported_mask: mask.clone(),
            });
        }
        let engine = model_store::insert_engine_prerequisite(&mut conn, &engine_prerequisite(), 0)
            .await
            .expect("engine prerequisite");
        let admission = pass_report(
            ModelSubject::SharedFamily { family: family() },
            ModelVersionId::SharedFamily {
                target: fixture.target.clone(),
            },
            QualificationCapability::CrossBodyAdmission,
            global,
            mask,
        );
        let dependencies = vec![
            DependencyRef::required(
                DependencyKind::FamilyVersion,
                DependencyTarget::family_version(&fixture.target),
            ),
            DependencyRef::required(
                DependencyKind::EngineQualification,
                DependencyTarget::engine_qualification(&engine),
            ),
        ];
        let admission = model_store::insert_report(
            &mut conn,
            &admission,
            &dependencies,
            &[],
            &EvidenceMembership::default(),
            0,
        )
        .await
        .expect("admission report");
        model_store::record_cohort_admission(
            &mut conn,
            &CohortAdmissionRequest {
                family: family(),
                target: fixture.target.clone(),
                report: admission,
                members: admitted,
                assessed_domain: DomainId::new(DOMAIN).expect("domain"),
            },
            1,
        )
        .await
        .expect("admission");
        admission
    }

    /// Selects each admitted version for native qualified matching with an accepted
    /// verdict from it for every stored image, as the rescoring after a selection writes.
    async fn score_admitted_images(fixture: &CohortFixture) {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let cohort = model_store::family_cohort(&mut conn, &family(), CohortRole::Admitted)
            .await
            .expect("admitted cohort");
        let images: Vec<String> = sqlx::query_scalar("SELECT id FROM contribution_images")
            .fetch_all(&mut *conn)
            .await
            .expect("images");
        let components = serde_json::to_string(&model_store::DiagnosticWeightComponents {
            look: 1.0,
            body: 1.0,
            contributor: looklab_schema::ContributorRef::new("contributor").expect("contributor"),
        })
        .expect("weight components");
        for member in cohort.members {
            let CohortMember::Admitted {
                realization: version,
                report,
                scope,
                ..
            } = member
            else {
                continue;
            };
            let subject = ModelSubject::BodyRealization {
                realization: version.realization.clone(),
            }
            .key();
            let candidate =
                looklab_schema::RealizationRevisionId::for_version(&version).to_string();
            let target = version.target.to_key();
            let scope_key = scope.key();
            sqlx::query(
                "INSERT INTO model_current_projections
                 (subject_key, \"use\", capability, scope_key, selected_report_id,
                  selected_candidate_kind, selected_candidate_id, selected_candidate_target,
                  selected_candidate_version, applicability, updated_at)
                 VALUES (?, 'qualified_match', 'native_prediction', ?, ?, 'body_realization', ?, ?, ?,
                         'current', 0)
                 ON CONFLICT (subject_key, \"use\", capability, scope_key) DO UPDATE
                 SET selected_report_id = excluded.selected_report_id,
                     selected_candidate_id = excluded.selected_candidate_id,
                     selected_candidate_target = excluded.selected_candidate_target,
                     selected_candidate_version = excluded.selected_candidate_version",
            )
            .bind(subject.as_str())
            .bind(scope_key.as_str())
            .bind(report.to_hex())
            .bind(&candidate)
            .bind(&target)
            .bind(i64::from(version.version.get()))
            .execute(&mut *conn)
            .await
            .expect("qualified selection");
            for image in &images {
                sqlx::query(
                    "INSERT OR REPLACE INTO model_qualified_image_stats
                     (subject_key, candidate_kind, candidate_id, candidate_target, scope_key,
                      image_id, rms_de, z, verdict, reason, weight_components, report_id,
                      computed_at)
                     VALUES (?, 'body_realization', ?, ?, ?, ?, 1.0, 0.0, 'accepted', NULL, ?, ?, 0)",
                )
                .bind(subject.as_str())
                .bind(&candidate)
                .bind(&target)
                .bind(scope_key.as_str())
                .bind(image)
                .bind(&components)
                .bind(report.to_hex())
                .execute(&mut *conn)
                .await
                .expect("qualified verdict");
            }
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn metadata() -> looklab_upload::ManifestMetadata {
        looklab_upload::ManifestMetadata {
            make: Some("Fujifilm".to_owned()),
            model: Some("X-T5".to_owned()),
            firmware: Some(FIRMWARE.to_owned()),
            lens_model: Some("XF 35mm F1.4 R".to_owned()),
            focal_length_mm: Some(35.0),
            iso: Some(200),
            shutter_seconds: Some(1.0),
            aperture_f_number: Some(2.0),
            exposure_compensation_ev: Some(0.0),
            as_shot_wb: None,
            capture_month: None,
            software: Some("looklab-test".to_owned()),
            render_tag: None,
            render_tag_malformed: false,
            look: Some(looklab_upload::LookSettings {
                white_balance: Some(looklab_upload::Tagged {
                    raw: 0x0002,
                    value: Some(looklab_upload::WhiteBalanceMode::Daylight),
                }),
                ..Default::default()
            }),
        }
    }

    fn metadata_with_firmware(firmware: &str) -> looklab_upload::ManifestMetadata {
        let mut metadata = metadata();
        metadata.firmware = Some(firmware.to_owned());
        metadata
    }

    fn metadata_at(index: usize) -> looklab_upload::ManifestMetadata {
        let mut metadata = metadata();
        metadata.shutter_seconds = Some(1.0 / (index as f64 + 1.0));
        metadata
    }

    async fn insert_out_of_scope_contribution(fixture: &CohortFixture) {
        insert_out_of_scope_for(fixture, &body()).await;
    }

    async fn insert_out_of_scope_for(fixture: &CohortFixture, body: &SchemaBodyId) {
        let dataset = looklab_fit::synth::dataset(&looklab_fit::synth::SynthConfig {
            seed: 21,
            images: 1,
            samples_per_image: 64,
            ..looklab_fit::synth::SynthConfig::default()
        });
        let credential = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials
             (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
             VALUES (?, ?, '{}', 'seeder', '[]', 1.2, 0, 'active')",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&fixture.pool)
        .await
        .expect("credential");
        let contribution = ContributionId::new();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
              target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'native', NULL, NULL, ?, ?, ?, ?,
                     'pending', 100)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .bind(body.as_str())
        .bind(OUT_OF_SCOPE_FIRMWARE)
        .bind(SIM)
        .bind(r#"[{"key":"highlight_tone","step":1,"source":"reproduced"}]"#)
        .execute(&fixture.pool)
        .await
        .expect("contribution");
        let samples = &dataset.images[0].samples;
        let bytes = looklab_samples::encode(samples).expect("encode samples");
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        std::fs::write(fixture.config.blobs.join(hex(&hash)), &bytes).expect("blob file");
        sqlx::query(
            "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
             ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
        )
        .bind(hash.as_slice())
        .execute(&fixture.pool)
        .await
        .expect("blob row");
        let image = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status)
             VALUES (?, ?, ?, ?, ?, NULL, 'pending')",
        )
        .bind(&image)
        .bind(contribution.as_str())
        .bind(hash.as_slice())
        .bind(i64::try_from(samples.n()).expect("samples"))
        .bind(
            serde_json::to_string(&metadata_with_firmware(OUT_OF_SCOPE_FIRMWARE))
                .expect("metadata"),
        )
        .execute(&fixture.pool)
        .await
        .expect("image");
    }

    fn sample_cell(rgb: [f32; 3]) -> CellId {
        let xyz = looklab_color::Xyz::from_array(rgb.map(f64::from));
        let input = looklab_model::LookInput::new(xyz);
        CellId::new(format!("cell-{}", looklab_fit::model_error::cell(&input))).expect("cell")
    }

    /// Inserts in-scope images and returns the full and reduced supported masks.
    async fn insert_in_scope_contribution(
        fixture: &CohortFixture,
        images: &[usize],
    ) -> (SupportedMask, SupportedMask) {
        let dataset = looklab_fit::synth::dataset(&looklab_fit::synth::SynthConfig {
            seed: 21,
            images: images.iter().copied().max().unwrap_or(0) + 1,
            samples_per_image: 200,
            ..looklab_fit::synth::SynthConfig::default()
        });
        let credential = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials
             (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
             VALUES (?, ?, '{}', 'seeder', '[]', 1.2, 0, 'active')",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&fixture.pool)
        .await
        .expect("credential");
        let contribution = ContributionId::new();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
              target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'native', NULL, NULL, ?, ?, ?, ?,
                     'pending', 100)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .bind(BODY)
        .bind(FIRMWARE)
        .bind(SIM)
        .bind(IN_SCOPE_SETTINGS)
        .execute(&fixture.pool)
        .await
        .expect("contribution");
        let mut full = SupportedMask::new();
        let mut per_image = Vec::new();
        for index in images {
            let samples = &dataset.images[*index].samples;
            let bytes = looklab_samples::encode(samples).expect("encode samples");
            let hash: [u8; 32] = Sha256::digest(&bytes).into();
            std::fs::write(fixture.config.blobs.join(hex(&hash)), &bytes).expect("blob file");
            sqlx::query(
                "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
                 ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
            )
            .bind(hash.as_slice())
            .execute(&fixture.pool)
            .await
            .expect("blob row");
            let image = uuid::Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO contribution_images
                 (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status)
                 VALUES (?, ?, ?, ?, ?, NULL, 'pending')",
            )
            .bind(&image)
            .bind(contribution.as_str())
            .bind(hash.as_slice())
            .bind(i64::try_from(samples.n()).expect("samples"))
            .bind(serde_json::to_string(&metadata_at(*index)).expect("metadata"))
            .execute(&fixture.pool)
            .await
            .expect("image");
            let mut cells = BTreeSet::new();
            for rgb in samples.in_rgb() {
                let cell = sample_cell(*rgb);
                full.insert(cell.clone());
                cells.insert(cell);
            }
            per_image.push(cells);
        }
        let reduced = per_image
            .iter()
            .find(|cells| cells.len() > 1)
            .map(|cells| {
                let removed = cells.iter().next().expect("cell");
                let mut mask = SupportedMask::new();
                for cell in full.iter() {
                    if cell != removed {
                        mask.insert(cell.clone());
                    }
                }
                mask
            })
            .unwrap_or_else(|| full.clone());
        (full, reduced)
    }

    async fn family_plan(fixture: &CohortFixture) -> FamilyPlan {
        let plans = discover(&fixture.pool, &fixture.config, &[])
            .await
            .expect("discover");
        plans
            .into_iter()
            .find(|plan| plan.family.as_str() == FAMILY)
            .expect("family plan")
    }

    async fn family_attempt(fixture: &CohortFixture) -> bool {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::fit_attempt(&mut conn, &SubjectKey::for_family(&family()))
            .await
            .expect("family attempt")
            .is_some()
    }

    async fn head_version(fixture: &CohortFixture) -> u32 {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::family_head(&mut conn, &family())
            .await
            .expect("head")
            .expect("family head")
            .target
            .version
            .get()
    }

    #[tokio::test]
    async fn an_admitted_cohort_routes_the_body_into_the_common_family_fit() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        let admission = record_admission(&fixture).await;
        let plan = family_plan(&fixture).await;
        assert_eq!(plan.kind, PlanKind::Qualified);
        assert_eq!(plan.cohort_report, Some(admission));
        let member = plan
            .members
            .iter()
            .find(|member| member.realization == fixture.realization)
            .expect("admitted member enters the family fit");
        assert!(member.admission.is_some());
        assert!(matches!(&member.scope, EvidenceScope::Qualified { .. }));
        assert!(
            plan.nonmembers
                .iter()
                .all(|member| member.realization != fixture.realization),
            "an in-scope admitted body is not also a pinned experimental candidate"
        );
        let head = {
            let mut conn = fixture.pool.acquire().await.expect("connection");
            model_store::family_head(&mut conn, &family())
                .await
                .expect("head")
        }
        .expect("family head");
        assert!(
            head.source_limited,
            "discovery alone does not clear the source limit"
        );
    }

    #[tokio::test]
    async fn an_unadmitted_body_stays_experimental_and_never_joins_the_seed_cohort() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        register_evidence(&fixture.pool, &fixture.realization).await;
        let plan = family_plan(&fixture).await;
        assert_eq!(plan.kind, PlanKind::SeedAdvance);
        assert!(
            plan.members.is_empty(),
            "missing seed membership must not enroll all evidence"
        );
        let nonmember = plan
            .nonmembers
            .iter()
            .find(|member| member.realization == fixture.realization)
            .expect("unadmitted body");
        assert!(matches!(&nonmember.scope, EvidenceScope::Experimental));
        assert!(nonmember.admission.is_none());
        assert!(
            plan.missing
                .iter()
                .any(|reason| reason.contains("no recorded members")),
            "the missing seed cohort is reported: {:?}",
            plan.missing
        );
    }

    #[tokio::test]
    async fn an_inapplicable_admitted_cohort_falls_back_to_the_seed_cohort() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, false).await;
        record_seed_cohort(&fixture.pool).await;
        record_admitted_cohort_without_admission(&fixture.pool).await;
        register_evidence(&fixture.pool, &fixture.realization).await;
        let plan = family_plan(&fixture).await;
        assert_eq!(plan.kind, PlanKind::SeedAdvance);
        let member = plan
            .members
            .iter()
            .find(|member| member.realization == fixture.realization)
            .expect("seed member");
        assert!(matches!(&member.scope, EvidenceScope::Seed));
        assert!(
            plan.missing
                .iter()
                .any(|reason| reason.contains("not applicable")),
            "the inapplicable admission is reported: {:?}",
            plan.missing
        );
    }

    #[tokio::test]
    async fn out_of_scope_admitted_evidence_does_not_schedule_a_second_member_fit() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        record_admission(&fixture).await;
        insert_out_of_scope_contribution(&fixture).await;
        let experimental = crate::pool::build(
            &fixture.pool,
            &fixture.config,
            &body(),
            &LookSlug::new(FAMILY).expect("look"),
            &fixture.realization,
            &EvidenceScope::Experimental,
        )
        .await
        .expect("experimental pool");
        assert!(
            experimental
                .images
                .iter()
                .any(|image| image.role == EvidenceRole::Native && image.is_eligible()),
            "the out-of-scope observation must stay eligible experimentally: {:?}",
            experimental
                .images
                .iter()
                .map(|image| &image.eligibility)
                .collect::<Vec<_>>()
        );
        let plan = family_plan(&fixture).await;
        assert_eq!(plan.kind, PlanKind::Qualified);
        assert!(
            plan.members.iter().any(|member| {
                member.realization == fixture.realization
                    && matches!(&member.scope, EvidenceScope::Qualified { .. })
            }),
            "the admitted body still enters the common family fit"
        );
        assert!(
            !plan
                .nonmembers
                .iter()
                .any(|member| member.realization == fixture.realization)
        );
    }

    #[tokio::test]
    async fn a_missing_seed_cohort_is_reported_as_a_refit_blocker() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        register_evidence(&fixture.pool, &fixture.realization).await;
        std::fs::remove_file(fixture.config.transforms.join("fujifilm-x-t5.yaml"))
            .expect("remove transform");
        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        let outcomes = run(&fixture.pool, &fixture.config, &[], &ownership)
            .await
            .expect("fit-free run");
        assert!(
            outcomes.iter().any(|(_, _, outcome)| matches!(
                outcome,
                RefitOutcome::Unavailable(reason) if reason.contains("no recorded members")
            )),
            "the refit reports the missing seed cohort: {outcomes:?}"
        );
    }

    async fn insert_target_manifest(fixture: &CohortFixture) {
        let document = LookDocument::from_look(
            identity(family().as_str(), "1.0.0").expect("identity"),
            Look::colorimetric(),
        )
        .expect("look document");
        let look_artifact = store_artifact(
            &fixture.config,
            LOOK_ARTIFACT,
            &document.encode().expect("look bytes"),
        )
        .expect("look artifact");
        let release = ReleaseRecord {
            version: 1,
            gauge: 1.0,
            gauge_convention: GaugeConvention::Relative,
            anchor: 1,
            clip_k: 0.03,
            output_space: looklab_fit::RgbSpace::Srgb,
            probes: Vec::new(),
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate_release(&TrustParams::default(), &GateInput::default())),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            gauge_designation: None,
            provenance: ProvenanceSummary::default(),
            created_at: 0,
        };
        let release_artifact = store_artifact(
            &fixture.config,
            RELEASE_ARTIFACT,
            &serde_json::to_vec(&release).expect("release"),
        )
        .expect("release artifact");
        let manifest = serde_json::to_string(&[look_artifact, release_artifact]).expect("manifest");
        sqlx::query(
            "INSERT INTO version_manifests (look_version_id, artifacts, created_at)
             VALUES ('classic-chrome-1', ?, 0)",
        )
        .bind(&manifest)
        .execute(&fixture.pool)
        .await
        .expect("manifest");
    }

    /// Mirrors the standalone fit's pool, partition, root and verdict inputs for its cache.
    async fn standalone_cache(
        fixture: &CohortFixture,
        plan: &FamilyPlan,
    ) -> (
        Vec<(ScopeMember, LookPool)>,
        Vec<LookPool>,
        RootData,
        ConsistencyScores,
    ) {
        let mut member_pools = Vec::new();
        for member in &plan.members {
            let pool = crate::pool::build(
                &fixture.pool,
                &fixture.config,
                &member.body,
                &plan.family,
                &member.realization,
                &member.scope,
            )
            .await
            .expect("member pool");
            if !pool.images.is_empty() {
                member_pools.push((member.clone(), pool));
            }
        }
        crate::pool::resolve_contributors(member_pools.iter_mut().map(|(_, pool)| pool))
            .expect("contributors");
        let scores = load_consistency_scores(&fixture.pool, &member_pools)
            .await
            .expect("scores");
        let subject = SubjectKey::for_family(&plan.family_id);
        let mut training_pools = Vec::new();
        for (_, pool) in &member_pools {
            let partition = partition_pool(pool, &subject).expect("partition");
            training_pools.push(training_pool(pool, &partition).expect("training pool"));
        }
        let roots = roots::load_family(&training_pools, &scores).expect("roots");
        (member_pools, training_pools, roots, scores)
    }

    /// Persists the standalone family fingerprint the worker compares before a fit.
    async fn persist_family_cache(fixture: &CohortFixture, plan: &FamilyPlan) {
        let (member_pools, training_pools, roots, scores) = standalone_cache(fixture, plan).await;
        let fingerprint = standalone_family_fingerprint(
            plan,
            &member_pools,
            &training_pools,
            &roots,
            &scores,
            &fit_options(&fixture.config),
        )
        .expect("family fingerprint");
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::record_pool_fingerprint(
            &mut conn,
            &SubjectKey::for_family(&plan.family_id),
            &fingerprint,
            0,
        )
        .await
        .expect("family fingerprint");
    }

    fn member_for(plan: &FamilyPlan, realization: &BodyRealizationId) -> ScopeMember {
        plan.members
            .iter()
            .find(|member| member.realization == *realization)
            .expect("member for realization")
            .clone()
    }

    #[tokio::test]
    async fn admission_without_new_images_does_not_skip_the_qualified_solve() {
        let mut fixture = fixture().await;
        fixture.config.sweep_budget = Some(1.0);
        insert_head(&fixture.pool, true).await;
        insert_target_manifest(&fixture).await;
        record_seed_cohort(&fixture.pool).await;
        let (full, _) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        let seed_plan = family_plan(&fixture).await;
        assert_eq!(seed_plan.kind, PlanKind::SeedAdvance);
        persist_family_cache(&fixture, &seed_plan).await;

        record_admission_with_mask(&fixture, full).await;
        score_admitted_images(&fixture).await;
        let qualified_plan = family_plan(&fixture).await;
        assert_eq!(qualified_plan.kind, PlanKind::Qualified);

        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        assert!(!family_attempt(&fixture).await);
        let outcomes = run(&fixture.pool, &fixture.config, &[], &ownership)
            .await
            .expect("run");
        assert!(
            family_attempt(&fixture).await,
            "admission without new images must start a canonical family attempt: {outcomes:?}"
        );
        assert_eq!(head_version(&fixture).await, 1);
    }

    #[tokio::test]
    async fn an_effective_admitted_mask_change_does_not_skip_the_qualified_solve() {
        let mut fixture = fixture().await;
        fixture.config.sweep_budget = Some(1.0);
        insert_head(&fixture.pool, true).await;
        insert_target_manifest(&fixture).await;
        record_seed_cohort(&fixture.pool).await;
        let (full, reduced) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        record_admission_with_mask(&fixture, full).await;
        score_admitted_images(&fixture).await;
        let qualified_plan = family_plan(&fixture).await;
        assert_eq!(qualified_plan.kind, PlanKind::Qualified);
        persist_family_cache(&fixture, &qualified_plan).await;

        record_admission_with_mask(&fixture, reduced).await;
        score_admitted_images(&fixture).await;
        let changed_plan = family_plan(&fixture).await;
        assert_eq!(changed_plan.kind, PlanKind::Qualified);

        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        assert!(!family_attempt(&fixture).await);
        let outcomes = run(&fixture.pool, &fixture.config, &[], &ownership)
            .await
            .expect("run");
        assert!(
            family_attempt(&fixture).await,
            "an effective admitted-mask change must start a canonical family attempt: {outcomes:?}"
        );
        assert_eq!(head_version(&fixture).await, 1);
    }

    #[tokio::test]
    async fn exclusively_experimental_evidence_preserves_the_qualified_skip() {
        let mut fixture = fixture().await;
        fixture.config.sweep_budget = Some(1.0);
        insert_head(&fixture.pool, true).await;
        insert_target_manifest(&fixture).await;
        record_seed_cohort(&fixture.pool).await;
        let (full, _) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        record_admission_with_mask(&fixture, full).await;
        score_admitted_images(&fixture).await;
        let qualified_plan = family_plan(&fixture).await;
        assert_eq!(qualified_plan.kind, PlanKind::Qualified);
        persist_family_cache(&fixture, &qualified_plan).await;
        assert!(!family_attempt(&fixture).await);

        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        let baseline = run(&fixture.pool, &fixture.config, &[], &ownership)
            .await
            .expect("baseline run");
        assert!(
            !family_attempt(&fixture).await,
            "the unchanged qualified cache must skip the family fit: {baseline:?}"
        );
        assert_eq!(head_version(&fixture).await, 1);

        insert_out_of_scope_for(&fixture, &second_body()).await;
        let changed_plan = family_plan(&fixture).await;
        assert_eq!(changed_plan.kind, PlanKind::Qualified);
        let second_ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        let outcomes = run(&fixture.pool, &fixture.config, &[], &second_ownership)
            .await
            .expect("run");
        assert!(
            !family_attempt(&fixture).await,
            "exclusively experimental evidence must preserve the family skip: {outcomes:?}"
        );
        assert_eq!(head_version(&fixture).await, 1);
    }

    #[tokio::test]
    async fn a_noncontributing_member_does_not_supply_the_common_gauge() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        let (full, _) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        record_admission_with_mask(&fixture, full).await;
        let plan = family_plan(&fixture).await;
        assert_eq!(plan.kind, PlanKind::Qualified);
        let contributing = member_for(&plan, &fixture.realization);
        let empty = member_for(&plan, &second_realization());

        let mut contributing_pool = crate::pool::build(
            &fixture.pool,
            &fixture.config,
            &contributing.body,
            &plan.family,
            &contributing.realization,
            &contributing.scope,
        )
        .await
        .expect("contributing pool");
        crate::pool::resolve_contributors(std::slice::from_mut(&mut contributing_pool))
            .expect("contributors");
        assert!(
            contributing_pool
                .images
                .iter()
                .any(|image| image.is_eligible()),
            "the contributing member must have eligible native images"
        );
        let empty_pool = crate::pool::build(
            &fixture.pool,
            &fixture.config,
            &empty.body,
            &plan.family,
            &empty.realization,
            &empty.scope,
        )
        .await
        .expect("empty pool");
        assert!(
            empty_pool.images.is_empty(),
            "the noncontributing member has no evidence rows"
        );

        let members = [
            (empty, empty_pool),
            (contributing.clone(), contributing_pool),
        ];
        let participating =
            BTreeSet::from([(contributing.body.clone(), contributing.realization.clone())]);
        let lineage = load_lineage(&fixture.pool, &fixture.config, &members, &participating)
            .await
            .expect("lineage");
        assert!(lineage.authoritative_missing.is_empty());
        assert_eq!(
            lineage
                .gauge
                .as_ref()
                .expect("gauge")
                .gauge
                .designated
                .as_str(),
            contributing.body.as_str(),
            "a noncontributing member must not supply the common gauge"
        );
    }

    #[tokio::test]
    async fn a_pinned_conditional_keeps_its_fixed_firmware_offsets() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        let (full, _) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        record_admission_with_mask(&fixture, full).await;
        let plan = family_plan(&fixture).await;
        let empty = member_for(&plan, &second_realization());
        let empty_pool = crate::pool::build(
            &fixture.pool,
            &fixture.config,
            &empty.body,
            &plan.family,
            &empty.realization,
            &empty.scope,
        )
        .await
        .expect("empty pool");
        assert!(
            empty_pool.images.is_empty(),
            "the pinned conditional has no evidence rows"
        );

        let members = [(empty.clone(), empty_pool)];
        let pinned = BTreeSet::from([(empty.body.clone(), empty.realization.clone())]);
        let pinned_lineage = load_lineage(&fixture.pool, &fixture.config, &members, &pinned)
            .await
            .expect("pinned lineage");
        let revision = &pinned_lineage.selected_revisions[&empty.realization];
        assert_eq!(
            pinned_firmware(&fixture.pool, &fixture.config, revision)
                .await
                .expect("firmware offsets"),
            vec![(saved_firmware(&empty.body), [0.1, 0.01])],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_fit::hierarchical::HierStateGeneration;

    fn endpoint_file(inventories: &str, residual_masks: &str) -> tempfile::NamedTempFile {
        use std::io::Write as _;

        let mut file = tempfile::NamedTempFile::new().expect("endpoint file");
        write!(
            file,
            r#"{{"checkpoint":{{"state":{{"generation":5,"fingerprint":266271727667330557,"outer_iterations":0,"bodies":[],"realizations":[],"families":[],"firmware":[],"sigma":[],"body_decrement":null,"families_certified":false,"converged":false}},"inventories":{inventories}}},"family_clips":[],"residual_masks":{residual_masks}}}"#
        )
        .expect("write endpoint");
        file
    }

    #[test]
    fn endpoint_file_preserves_original_generation_and_integer_fingerprint() {
        let file = endpoint_file("{}", "[]");
        let endpoint = StoredNativeEndpoint::load(file.path())
            .expect("parse endpoint")
            .rebind(&mut BTreeMap::new())
            .expect("rebind empty inventories");
        assert_eq!(endpoint.state.generation, HierStateGeneration(5));
        assert_eq!(endpoint.state.fingerprint.0, 266_271_727_667_330_557);
    }

    #[test]
    fn endpoint_file_rejects_inventories_outside_saved_subjects() {
        let file = endpoint_file(r#"{"fujifilm/x-t5":{"exposure":{},"wb":{}}}"#, "[]");
        let error = StoredNativeEndpoint::load(file.path())
            .expect("parse endpoint")
            .rebind(&mut BTreeMap::new())
            .expect_err("unbound inventory");
        assert!(matches!(error, WorkerError::Data(_)));
    }

    #[test]
    fn endpoint_file_rejects_residual_masks_outside_saved_targets() {
        let masks = serde_json::json!([{
            "target": {"family": "provia", "version": 1},
            "lambdas": looklab_fit::StageLambdas::default(),
            "residual_free": [true, false],
        }])
        .to_string();
        let file = endpoint_file("{}", &masks);
        let error = StoredNativeEndpoint::load(file.path())
            .expect("parse endpoint")
            .rebind(&mut BTreeMap::new())
            .expect_err("unbound residual mask");
        assert!(matches!(error, WorkerError::Data(_)));
    }

    #[test]
    fn body_names_come_from_the_published_snapshot() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("bodies")).expect("bodies");
        let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/bodies");
        for name in ["fujifilm-x-t5.body.yaml", "fujifilm-x-t5.yaml"] {
            std::fs::copy(shipped.join(name), root.join("bodies").join(name))
                .expect("snapshot body file");
        }
        let body = UploadBodyId::new("fujifilm/x-t5").expect("body");
        let member = ScopeMember {
            body: body.clone(),
            realization: BodyRealizationId {
                body: looklab_schema::BodyId::new("fujifilm/x-t5").expect("body"),
                epoch: looklab_schema::ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new("provia").expect("sim"),
            },
            scope: EvidenceScope::Seed,
            admission: None,
        };
        let names = body_display_names(root, std::slice::from_ref(&member));
        assert_eq!(names.get(&body).map(String::as_str), Some("Fujifilm X-T5"));
    }

    fn subject() -> SubjectKey {
        SubjectKey::for_family(&LookId::new("classic-chrome").expect("family"))
    }

    fn all_supported_probes(look: &looklab_model::Look) -> ProbeUncertainty {
        let ids = looklab_model::probes::v1();
        ProbeUncertainty {
            probes: ids
                .probes
                .iter()
                .enumerate()
                .map(|(index, probe)| looklab_fit::ProbeEstimate {
                    id_hint: index,
                    ucs: look.eval(probe.xyz),
                    covariance: [[0.0; 3]; 3],
                    sigma_de: 0.0,
                    post_ucs: look.eval(probe.xyz),
                    post_covariance: [[0.0; 3]; 3],
                    post_sigma_de: 0.0,
                    bias_de: 0.0,
                    pre_clip_reliable: true,
                    gamut_edge: false,
                    density: 1.0,
                    supported_sigma: true,
                    supported_density: true,
                    supported_clusters: true,
                    supported_bias: true,
                    supported_evidence: true,
                    supported: true,
                    support_withheld: false,
                    clusters: 5,
                })
                .collect(),
            ids: ids.probes.iter().map(|probe| probe.id.clone()).collect(),
            supported_fraction: 1.0,
        }
    }

    #[test]
    fn a_published_mask_requires_a_renderable_probe() {
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let mut probes = all_supported_probes(&look);
        probes.ids[0] = looklab_model::ProbeId::new("not-a-v1-probe");
        let bits = published_support(&look, &probes);
        assert_eq!(
            bits[0], 0.0,
            "a probe with no v1 definition published support"
        );
        assert!(
            bits[1..].contains(&1.0),
            "no feasible probe published support"
        );

        probes.ids[0] = looklab_model::probes::v1().probes[0].id.clone();
        probes.probes[0].supported = false;
        assert_eq!(published_support(&look, &probes)[0], 0.0);
    }

    #[test]
    fn a_published_mask_requires_the_evidence_cause() {
        const MID_GRAY: usize = 30;
        let look = looklab_model::Look::colorimetric_spline().expect("look");
        let mut probes = all_supported_probes(&look);
        probes.probes[MID_GRAY].supported_evidence = false;
        probes.probes[MID_GRAY].supported = false;

        let stored = stored_probes(&look, &probes);
        let probe = &stored[MID_GRAY].support;
        assert!(!probe.evidence);
        assert!(!probe.supported(), "the mask ignored the evidence cause");
        assert!(probe.sigma && probe.density && probe.clusters && probe.bias);
        assert!(stored.iter().any(|probe| probe.support.supported()));

        let candidate = candidate_estimates(&look, &probes, looklab_color::RgbSpace::Srgb);
        let probe = &candidate.probes[MID_GRAY].support;
        assert!(!probe.evidence);
        assert!(!probe.supported(), "the mask ignored the evidence cause");
        assert!(candidate.probes.iter().any(|probe| probe.supported()));
    }

    #[test]
    fn diagnostic_fingerprint_gate_requires_an_identical_stored_value() {
        assert!(diagnostic_unchanged(Some("abc"), "abc"));
        assert!(!diagnostic_unchanged(Some("abc"), "abd"));
        assert!(!diagnostic_unchanged(None, "abc"));
    }

    #[test]
    fn diagnostic_digest_changes_with_every_input() {
        let reference = diagnostic_digest("base", "input", "options", 7, Some(b"transform"));
        assert_eq!(
            reference,
            diagnostic_digest("base", "input", "options", 7, Some(b"transform"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("other", "input", "options", 7, Some(b"transform"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("base", "other", "options", 7, Some(b"transform"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("base", "input", "other", 7, Some(b"transform"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("base", "input", "options", 8, Some(b"transform"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("base", "input", "options", 7, Some(b"other"))
        );
        assert_ne!(
            reference,
            diagnostic_digest("base", "input", "options", 7, None)
        );
    }

    #[test]
    fn diagnostic_options_ignore_the_thread_count() {
        let serial = HierOptions {
            threads: looklab_fit::FitThreads::SERIAL,
            ..HierOptions::default()
        };
        let parallel = HierOptions {
            threads: looklab_fit::FitThreads::new(
                std::num::NonZeroUsize::new(8).expect("eight threads"),
            ),
            ..HierOptions::default()
        };
        assert_eq!(diagnostic_options(&serial), diagnostic_options(&parallel));
        let more_outer = HierOptions {
            outer_iterations: serial.outer_iterations + 1,
            ..serial.clone()
        };
        assert_ne!(diagnostic_options(&serial), diagnostic_options(&more_outer));
    }

    #[tokio::test]
    async fn no_data_pending_is_drained_and_a_new_arrival_queues_a_successor() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let subject = subject();
        {
            let mut conn = pool.acquire().await.expect("connection");
            model_store::note_evidence_arrival(&mut conn, &subject, 0)
                .await
                .expect("pending arrival");
        }
        let config = WorkerConfig::new(&db, dir.path().join("blobs"));
        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        run(&pool, &config, &[], &ownership)
            .await
            .expect("no-data run");
        assert!(
            enqueue_pending(&pool, &config, 1)
                .await
                .expect("enqueue")
                .is_none(),
            "a no-data generation must be consumed"
        );
        {
            let mut conn = pool.acquire().await.expect("connection");
            model_store::note_evidence_arrival(&mut conn, &subject, 2)
                .await
                .expect("successor arrival");
        }
        assert!(
            enqueue_pending(&pool, &config, 3)
                .await
                .expect("enqueue")
                .is_some(),
            "a later arrival must queue a successor"
        );
    }

    fn group(token: &str) -> EvidenceGroupId {
        EvidenceGroupId::new(token).expect("group")
    }

    async fn pending_fixture() -> (tempfile::TempDir, SqlitePool, WorkerConfig) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let config = WorkerConfig::new(&db, dir.path().join("blobs"));
        (dir, pool, config)
    }

    async fn queued_refits(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT payload FROM jobs WHERE kind = 'nightly_refit' AND status = 'queued'",
        )
        .fetch_all(pool)
        .await
        .expect("queued refits")
    }

    #[tokio::test]
    async fn concurrent_pending_enqueues_one_all_body_successor() {
        let (_dir, pool, config) = pending_fixture().await;
        {
            let mut conn = pool.acquire().await.expect("connection");
            model_store::note_evidence_arrival(&mut conn, &subject(), 0)
                .await
                .expect("pending");
        }
        let (left, right) = tokio::join!(
            enqueue_pending(&pool, &config, 1),
            enqueue_pending(&pool, &config, 1)
        );
        let returned = usize::from(left.expect("left").is_some())
            + usize::from(right.expect("right").is_some());
        assert_eq!(returned, 1);
        let queued = queued_refits(&pool).await;
        assert_eq!(queued.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&queued[0])
                .expect("payload")
                .get("bodies")
                .and_then(|bodies| bodies.as_array())
                .map(Vec::len),
            Some(0)
        );
    }

    #[tokio::test]
    async fn a_running_refit_permits_one_queued_successor() {
        let (_dir, pool, config) = pending_fixture().await;
        {
            let mut conn = pool.acquire().await.expect("connection");
            model_store::note_evidence_arrival(&mut conn, &subject(), 0)
                .await
                .expect("pending");
        }
        let job = crate::jobs::enqueue(&pool, &JobPayload::NightlyRefit { bodies: Vec::new() }, 0)
            .await
            .expect("running job");
        sqlx::query("UPDATE jobs SET status = 'running' WHERE id = ?")
            .bind(job.as_str())
            .execute(&pool)
            .await
            .expect("running");
        assert!(
            enqueue_pending(&pool, &config, 1)
                .await
                .expect("enqueue")
                .is_some()
        );
        assert_eq!(queued_refits(&pool).await.len(), 1);
    }

    #[tokio::test]
    async fn a_narrow_queued_refit_does_not_suppress_another_body() {
        let (_dir, pool, config) = pending_fixture().await;
        let body = UploadBodyId::new("fujifilm/x-t5").expect("body");
        let realization = BodyRealizationId {
            body: body.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
        };
        let subject = ModelSubject::BodyRealization { realization }.key();
        {
            let mut conn = pool.acquire().await.expect("connection");
            model_store::note_evidence_arrival(&mut conn, &subject, 0)
                .await
                .expect("pending");
        }
        crate::jobs::enqueue(
            &pool,
            &JobPayload::NightlyRefit {
                bodies: vec![UploadBodyId::new("sony/a7").expect("other")],
            },
            0,
        )
        .await
        .expect("narrow job");
        assert!(
            enqueue_pending(&pool, &config, 1)
                .await
                .expect("enqueue")
                .is_some()
        );
        let queued = queued_refits(&pool).await;
        assert_eq!(queued.len(), 2);
        assert!(queued.iter().any(|payload| {
            serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|value| {
                    value
                        .get("bodies")
                        .and_then(|bodies| bodies.as_array())
                        .map(Vec::len)
                })
                == Some(0)
        }));
    }

    #[tokio::test]
    async fn a_body_scoped_refit_leaves_another_bodys_pending_evidence() {
        let (_dir, pool, config) = pending_fixture().await;
        let examined = UploadBodyId::new("fujifilm/x-t5").expect("body");
        let unvisited = BodyRealizationId {
            body: UploadBodyId::new("sony/a7").expect("body"),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
        };
        let visited_subject = ModelSubject::BodyRealization {
            realization: BodyRealizationId {
                body: examined.clone(),
                epoch: ControlEpochId::new(99),
                native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
            },
        }
        .key();
        let family_subject =
            SubjectKey::for_family(&LookId::new("classic-chrome").expect("family"));
        let subject = ModelSubject::BodyRealization {
            realization: unvisited,
        }
        .key();
        {
            let mut conn = pool.acquire().await.expect("connection");
            for pending in [&subject, &visited_subject, &family_subject] {
                model_store::note_evidence_arrival(&mut conn, pending, 0)
                    .await
                    .expect("pending arrival");
            }
        }
        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        run(&pool, &config, std::slice::from_ref(&examined), &ownership)
            .await
            .expect("scoped run");
        assert!(
            enqueue_pending(&pool, &config, 1)
                .await
                .expect("enqueue")
                .is_some(),
            "an unvisited body's evidence must still queue a successor"
        );
        for (subject, consumed) in [
            (&visited_subject, true),
            (&subject, false),
            (&family_subject, false),
        ] {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM model_pending_consumption WHERE subject_key = ?",
            )
            .bind(subject.as_str())
            .fetch_one(&pool)
            .await
            .expect("consumption");
            assert_eq!(
                count > 0,
                consumed,
                "scoped acknowledgment must only consume examined subjects"
            );
        }
    }

    #[tokio::test]
    async fn a_fitting_window_arrival_stays_pending_and_queues_a_successor() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let mut config = WorkerConfig::new(&db, dir.path().join("blobs"));
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let transforms = dir.path().join("transforms");
        std::fs::create_dir_all(&transforms).expect("transform dir");
        std::fs::write(
            transforms.join("fujifilm-x-t5.yaml"),
            "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
",
        )
        .expect("transform file");
        config.transforms = transforms;

        let body = UploadBodyId::new("fujifilm/x-t5").expect("body");
        let examined = ModelSubject::BodyRealization {
            realization: BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
            },
        }
        .key();
        let unvisited = ModelSubject::BodyRealization {
            realization: BodyRealizationId {
                body: UploadBodyId::new("sony/a7").expect("body"),
                epoch: ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
            },
        }
        .key();
        let unplanned = ModelSubject::BodyRealization {
            realization: BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(99),
                native_sim: looklab_schema::SimKey::new("classic_chrome").expect("sim"),
            },
        }
        .key();
        {
            let mut conn = pool.acquire().await.expect("connection");
            for subject in [&examined, &unvisited, &unplanned] {
                model_store::note_evidence_arrival(&mut conn, subject, 0)
                    .await
                    .expect("pending arrival");
            }
        }
        // The fit registers its dependency snapshot after observing its inputs.
        let trigger = format!(
            "CREATE TRIGGER arrival_during_fit AFTER INSERT ON model_dependency_generations
             WHEN NEW.kind = 'schema'
             BEGIN
               INSERT INTO model_pending_work (subject_key, generation, updated_at)
               VALUES ('{}', 1, 0), ('{}', 1, 0)
               ON CONFLICT (subject_key) DO UPDATE
               SET generation = model_pending_work.generation + 1,
                   updated_at = excluded.updated_at;
             END",
            examined.as_str(),
            unplanned.as_str()
        );
        sqlx::query(&trigger)
            .execute(&pool)
            .await
            .expect("arrival trigger");

        let ownership = JobOwnership {
            id: JobId::new(),
            attempts: 1,
        };
        let outcomes = run(&pool, &config, std::slice::from_ref(&body), &ownership)
            .await
            .expect("fit-free run");
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(&outcomes[0].2, RefitOutcome::Unavailable(_)),
            "the fixture must stop before a numerical fit"
        );

        for subject in [&examined, &unplanned] {
            let (pending, consumed): (i64, i64) = sqlx::query_as(
                "SELECT p.generation, COALESCE(c.generation, 0)
                 FROM model_pending_work p
                 LEFT JOIN model_pending_consumption c ON c.subject_key = p.subject_key
                 WHERE p.subject_key = ?",
            )
            .bind(subject.as_str())
            .fetch_one(&pool)
            .await
            .expect("examined pending");
            assert!(
                consumed >= 1,
                "the generation observed before fitting must be consumed"
            );
            assert!(
                pending > consumed,
                "an arrival during fitting must stay pending"
            );
        }
        assert!(
            enqueue_pending(&pool, &config, 1)
                .await
                .expect("enqueue")
                .is_some(),
            "an arrival during fitting must queue a successor"
        );
        let unvisited_consumed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_pending_consumption WHERE subject_key = ?",
        )
        .bind(unvisited.as_str())
        .fetch_one(&pool)
        .await
        .expect("unvisited consumption");
        assert_eq!(
            unvisited_consumed, 0,
            "a body-scoped run must not consume an unvisited body's arrival"
        );
    }

    #[test]
    fn partition_is_deterministic_and_leaves_a_training_set() {
        let subject = subject();
        let groups: Vec<EvidenceGroupId> = (0..12)
            .map(|index| group(&format!("image-{index}")))
            .collect();
        let first = assessment_partition(&subject, &groups);
        let second = assessment_partition(&subject, &groups);
        assert_eq!(first, second);
        assert!(first.len() < groups.len());
        assert_eq!(
            partition_policy_digest(&subject, &first),
            partition_policy_digest(&subject, &second)
        );
    }

    #[test]
    fn a_single_group_is_never_held_out() {
        let subject = subject();
        let groups = vec![group("image-0")];
        assert!(assessment_partition(&subject, &groups).is_empty());
    }

    fn reputation_image<'a>(
        credential: &'a CredentialId,
        role: EvidenceRole,
        eligible: bool,
        chart: bool,
        contribution: &'a ContributionId,
        outcome: Option<ImageOutcome>,
    ) -> ReputationImage<'a> {
        ReputationImage {
            role,
            eligible,
            chart,
            contribution,
            credential,
            outcome,
        }
    }

    #[test]
    fn native_qualified_evidence_updates_reputation_counts() {
        let credential =
            CredentialId::try_from("00000000-0000-0000-0000-0000000000a1").expect("credential");
        let contribution =
            ContributionId::try_from("00000000-0000-0000-0000-0000000000b1").expect("contribution");
        let counts = reputation_counts([
            reputation_image(
                &credential,
                EvidenceRole::Native,
                true,
                false,
                &contribution,
                Some(ImageOutcome::Accepted),
            ),
            reputation_image(
                &credential,
                EvidenceRole::Native,
                true,
                false,
                &contribution,
                Some(ImageOutcome::Quarantined),
            ),
        ]);
        let counts = counts.get(&credential).expect("credential counts");
        assert_eq!(
            (counts.total, counts.accepted, counts.quarantined),
            (2, 1, 1)
        );
    }

    #[test]
    fn recipe_and_ineligible_evidence_leave_reputation_unchanged() {
        let credential =
            CredentialId::try_from("00000000-0000-0000-0000-0000000000a2").expect("credential");
        let contribution =
            ContributionId::try_from("00000000-0000-0000-0000-0000000000b2").expect("contribution");
        let counts = reputation_counts([
            reputation_image(
                &credential,
                EvidenceRole::Recipe,
                true,
                false,
                &contribution,
                Some(ImageOutcome::Accepted),
            ),
            reputation_image(
                &credential,
                EvidenceRole::Native,
                false,
                false,
                &contribution,
                Some(ImageOutcome::Accepted),
            ),
        ]);
        assert!(
            counts
                .get(&credential)
                .is_none_or(|counts| counts.total == 0)
        );
    }

    #[test]
    fn recipe_siblings_do_not_change_a_native_chart_pass() {
        let credential =
            CredentialId::try_from("00000000-0000-0000-0000-0000000000a3").expect("credential");
        let contribution =
            ContributionId::try_from("00000000-0000-0000-0000-0000000000b3").expect("contribution");
        let counts = reputation_counts([
            reputation_image(
                &credential,
                EvidenceRole::Native,
                true,
                true,
                &contribution,
                Some(ImageOutcome::Accepted),
            ),
            reputation_image(
                &credential,
                EvidenceRole::Recipe,
                true,
                true,
                &contribution,
                Some(ImageOutcome::Quarantined),
            ),
        ]);
        let counts = counts.get(&credential).expect("credential counts");
        assert_eq!(
            (counts.total, counts.accepted, counts.passing_charts),
            (1, 1, 1)
        );
    }

    #[test]
    fn wb_classes_are_keyed_by_the_enum_value() {
        let schema = looklab_schema::validate_control_schema(
            "body: fujifilm/x-t5
epochs:
  - id: 1
    firmware: { from: '1.00', to: '1.99' }
    native_sims:
      - key: classic_chrome
        look: classic-chrome
        makernote: { tag: FilmMode, value: 0x0600 }
    exposure_modes:
      - key: dr100
    controls:
      - key: white_balance
        type: enum
        values: [daylight, auto]
        default: auto
        look_affecting: true
        affects: [wb]
    solve_plan: []
",
        )
        .expect("schema");
        let epoch = &schema.epochs[0];
        let modes = mode_maps(&[epoch], &BTreeSet::new());
        assert_eq!(modes.wb.len(), 2);
        assert_eq!(
            modes.wb.get(&WbModeClass(1)).map(WbModeKey::as_str),
            Some("daylight")
        );
    }

    const NATIVE_BODY: &str = "fujifilm/x-t5";
    const NATIVE_FIRMWARE: &str = "1.00";
    const NATIVE_WB: &str = "Daylight";
    const NATIVE_PINNED_EXPOSURE_EV: f64 = 1.0;
    const NATIVE_CLIP_K: f64 = 0.03;

    struct NativeEvidence {
        membership: EvidenceMembership,
        default_combination: looklab_schema::SettingCombination,
        nondefault_combination: looklab_schema::SettingCombination,
        firmware: looklab_schema::FirmwareId,
        wb_mode: WbModeKey,
    }

    fn native_probe_indices(look: &Look) -> BTreeSet<usize> {
        use looklab_fit::model_error::{
            MODEL_C_BINS, MODEL_S_BINS, MODEL_S_MAX, MODEL_S_MIN, region,
        };
        use looklab_model::basis::C_MAX;
        let probes = looklab_model::probes::v1();
        let space = looklab_color::RgbSpace::Srgb;
        let color_width = C_MAX / MODEL_C_BINS as f64;
        let s_span = (MODEL_S_MAX - MODEL_S_MIN) / MODEL_S_BINS as f64;
        let mut best: Option<(usize, f64)> = None;
        for (index, probe) in probes.probes.iter().enumerate() {
            let input = looklab_model::LookInput::new(probe.xyz);
            if !(input.s.is_finite() && input.h_in.is_finite() && input.c_in.is_finite()) {
                continue;
            }
            if input.c_in <= 0.02 {
                continue;
            }
            // The fail case observes the same scene at zero offset; both exposures stay in one cell.
            let shifted = input.s + NATIVE_PINNED_EXPOSURE_EV;
            if region(input.s, input.h_in) != region(shifted, input.h_in) {
                continue;
            }
            let bin = ((input.s - MODEL_S_MIN) / s_span).floor();
            let lower = MODEL_S_MIN + bin * s_span;
            let upper = lower + s_span;
            let s_margin = [input.s, shifted]
                .into_iter()
                .map(|s| (s - lower).min(upper - s))
                .fold(f64::INFINITY, f64::min);
            let hue_within = input.h_in.rem_euclid(30.0);
            let hue_margin = hue_within.min(30.0 - hue_within);
            let color_within = input.c_in.rem_euclid(color_width);
            let color_margin = color_within.min(color_width - color_within);
            let clip_margin = native_preclip_rgb(look, probe.xyz, space)
                .into_iter()
                .map(|channel| (channel - NATIVE_CLIP_K).min((1.0 - NATIVE_CLIP_K) - channel))
                .fold(f64::INFINITY, f64::min);
            if s_margin < 0.5 || hue_margin < 5.0 || color_margin < 5.0 || clip_margin < 0.05 {
                continue;
            }
            let margin = hue_margin.min(color_margin);
            if best.is_none_or(|(_, best_margin)| margin > best_margin) {
                best = Some((index, margin));
            }
        }
        let (index, _) = best.expect(
            "the v1 probe set needs a chromatic probe inside one cell under the pinned exposure offset",
        );
        BTreeSet::from([index])
    }

    fn native_release_probes(selected: &BTreeSet<usize>) -> Vec<StoredProbe> {
        looklab_model::probes::v1()
            .probes
            .iter()
            .enumerate()
            .map(|(index, probe)| StoredProbe {
                id: probe.id.clone(),
                sigma: 0.5,
                sigma_post: 0.5,
                bias_de: 0.0,
                pre_clip_identified: true,
                support: if selected.contains(&index) {
                    TrustProbeSupport {
                        sigma: true,
                        density: true,
                        clusters: true,
                        bias: true,
                        evidence: true,
                    }
                } else {
                    TrustProbeSupport::default()
                },
            })
            .collect()
    }

    fn native_modes() -> BodyModes {
        let mut modes = BodyModes::default();
        modes.exposure.insert(
            ExposureModeId(0),
            ExposureModeKey::new("dr100").expect("exposure mode"),
        );
        modes
    }

    fn native_default_settings(epoch: &Epoch) -> Settings {
        let mut settings = Settings::new();
        for control in &epoch.controls {
            settings.set(
                control.key.clone(),
                crate::assessment::default_value(control),
            );
        }
        settings
    }

    fn native_wire_settings(epoch: &Epoch, settings: &Settings) -> String {
        use looklab_upload::{ControlEntry, ControlSettings, SettingSource, StepIndex};
        let entries = epoch
            .controls
            .iter()
            .filter_map(|control| {
                let value = settings.get(&control.key)?;
                let step = match value {
                    ControlValue::Step(step) => *step,
                    ControlValue::Enum(name) => control
                        .values
                        .as_ref()?
                        .iter()
                        .position(|candidate| candidate == name)?
                        as i64,
                    ControlValue::Bool(value) => i64::from(*value),
                };
                Some(ControlEntry::new(
                    control.key.clone(),
                    StepIndex::new(step),
                    SettingSource::Reproduced,
                ))
            })
            .collect();
        serde_json::to_string(&ControlSettings::new(entries).expect("settings"))
            .expect("settings json")
    }

    fn native_metadata(n: usize) -> looklab_upload::ManifestMetadata {
        use looklab_upload::{LookSettings, ManifestMetadata, Tagged, WhiteBalanceMode};
        ManifestMetadata {
            make: Some("Fujifilm".to_owned()),
            model: Some("X-T5".to_owned()),
            firmware: Some(NATIVE_FIRMWARE.to_owned()),
            lens_model: None,
            focal_length_mm: None,
            iso: Some(200),
            shutter_seconds: Some(1.0 / (n as f64 + 1.0)),
            aperture_f_number: Some(2.0),
            exposure_compensation_ev: Some(0.0),
            as_shot_wb: None,
            capture_month: None,
            software: Some("looklab-test".to_owned()),
            render_tag: None,
            render_tag_malformed: false,
            look: Some(LookSettings {
                white_balance: Some(Tagged {
                    raw: 0x0002,
                    value: Some(WhiteBalanceMode::Daylight),
                }),
                ..Default::default()
            }),
        }
    }

    fn native_preclip_rgb(
        look: &Look,
        scene: looklab_color::Xyz,
        space: looklab_color::RgbSpace,
    ) -> [f64; 3] {
        let ucs = look.eval(scene);
        let jmh = looklab_color::ucs::ucs_to_jmh(ucs, looklab_color::ucs::UcsSpace::Ucs);
        let xyz = looklab_model::solve::reference_model().jmh_to_xyz(jmh);
        let rgb = space.xyz_to_rgb_linear(xyz);
        [rgb.r, rgb.g, rgb.b]
    }

    fn native_render(
        look: &Look,
        scene: looklab_color::Xyz,
        space: looklab_color::RgbSpace,
        clip_k: f64,
    ) -> [f32; 3] {
        let ucs = post_clip(look, scene, space, clip_k);
        let jmh = looklab_color::ucs::ucs_to_jmh(ucs, looklab_color::ucs::UcsSpace::Ucs);
        let xyz = looklab_model::solve::reference_model().jmh_to_xyz(jmh);
        let rgb = space.xyz_to_rgb_linear(xyz);
        [rgb.r as f32, rgb.g as f32, rgb.b as f32]
    }

    async fn native_evidence(
        pool: &SqlitePool,
        config: &WorkerConfig,
        epoch: &Epoch,
        look: &Look,
        observed_exposure_ev: f64,
    ) -> NativeEvidence {
        use looklab_samples::{
            InputSpace, OutputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion,
            SampleFlags, SampleHeader, SampleSet,
        };
        let space = looklab_color::RgbSpace::Srgb;
        let selected = native_probe_indices(look);
        let probes = looklab_model::probes::v1();
        let gain = libm::pow(2.0, observed_exposure_ev);
        let mut in_rgb = Vec::new();
        let mut out_rgb = Vec::new();
        for index in &selected {
            let scene = probes.probes[*index].xyz;
            in_rgb.push([
                (scene.x / gain) as f32,
                (scene.y / gain) as f32,
                (scene.z / gain) as f32,
            ]);
            out_rgb.push(native_render(look, scene, space, NATIVE_CLIP_K));
        }
        while in_rgb.len() < 2 {
            let first = in_rgb[0];
            let first_out = out_rgb[0];
            in_rgb.push(first);
            out_rgb.push(first_out);
        }
        let n = in_rgb.len();
        let samples = SampleSet::new(
            SampleHeader {
                n: u32::try_from(n).expect("sample count"),
                input_space: InputSpace::CameraRgbWbLinear,
                output_space: OutputSpace::Srgb,
                wb_multipliers: [1.0, 1.0, 1.0],
                cct_hint_k: 0.0,
                exposure_hint_ev: 0.0,
                rerender_group: None,
                prep_version: PrepVersion::new(1),
                prior_transform_version: PriorTransformVersion::new(1),
                prep_params_hash: PrepParamsHash::new([0; 32]),
            },
            in_rgb,
            out_rgb,
            vec![1.0; n],
            vec![SampleFlags::NONE; n],
        )
        .expect("samples");

        let credential = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials
             (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
             VALUES (?, ?, '{}', 'new', '[]', 0.5, 0, 'active')",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(pool)
        .await
        .expect("credential");

        let default_settings = native_default_settings(epoch);
        let mut nondefault_settings = default_settings.clone();
        nondefault_settings.set(
            looklab_schema::ControlKey::new("dynamic_range").expect("control"),
            ControlValue::Enum(looklab_schema::EnumValue::new("dr200").expect("dynamic range")),
        );
        nondefault_settings.set(
            looklab_schema::ControlKey::new("color").expect("control"),
            ControlValue::Step(1),
        );
        let default_json = native_wire_settings(epoch, &default_settings);
        let nondefault_json = native_wire_settings(epoch, &nondefault_settings);

        let mut groups = Vec::new();
        for _ in 0..5 {
            let image =
                native_insert_image(pool, config, &credential, &default_json, &samples).await;
            groups.push(EvidenceGroupId::new(image).expect("group"));
        }
        let image =
            native_insert_image(pool, config, &credential, &nondefault_json, &samples).await;
        groups.push(EvidenceGroupId::new(image).expect("group"));

        let membership = EvidenceMembership {
            groups: groups
                .into_iter()
                .map(|group| looklab_server::model_store::EvidenceGroup {
                    group,
                    role: StoredEvidenceRole::Assessment,
                })
                .collect(),
            ..EvidenceMembership::default()
        };
        NativeEvidence {
            membership,
            default_combination: crate::assessment::setting_combination(&default_settings, epoch),
            nondefault_combination: crate::assessment::setting_combination(
                &nondefault_settings,
                epoch,
            ),
            firmware: looklab_schema::FirmwareId {
                body: looklab_schema::BodyId::new(NATIVE_BODY).expect("body"),
                epoch: ControlEpochId::new(1),
                version: NATIVE_FIRMWARE.parse().expect("firmware"),
            },
            wb_mode: WbModeKey::new(NATIVE_WB).expect("wb mode"),
        }
    }

    async fn native_insert_image(
        pool: &SqlitePool,
        config: &WorkerConfig,
        credential: &CredentialId,
        settings: &str,
        samples: &looklab_samples::SampleSet,
    ) -> String {
        let bytes = looklab_samples::encode(samples).expect("encode samples");
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        std::fs::write(config.blobs.join(db::hex(&hash)), &bytes).expect("blob file");
        sqlx::query(
            "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
             ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
        )
        .bind(hash.as_slice())
        .execute(pool)
        .await
        .expect("blob row");
        let contribution = ContributionId::new();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
              target_look_id, body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'native', 'classic-chrome', ?, ?, 'classic_chrome', ?, 'pending', 0)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .bind(NATIVE_BODY)
        .bind(NATIVE_FIRMWARE)
        .bind(settings)
        .execute(pool)
        .await
        .expect("contribution");
        let image = uuid::Uuid::new_v4().to_string();
        let meta = serde_json::to_string(&native_metadata(samples.n())).expect("metadata");
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status)
             VALUES (?, ?, ?, ?, ?, NULL, 'pending')",
        )
        .bind(&image)
        .bind(contribution.as_str())
        .bind(hash.as_slice())
        .bind(i64::try_from(samples.n()).expect("sample count"))
        .bind(meta)
        .execute(pool)
        .await
        .expect("image");
        image
    }

    async fn native_assessment(
        observed_exposure_ev: f64,
        stage: RealizationStage,
    ) -> (looklab_schema::ModelReport, NativeEvidence, usize) {
        use looklab_body::{A0Source, BodyId as TransformBodyId, BodyPrior, TransformVersion};
        use looklab_color::Mat3;
        use looklab_fit::RgbSpace;
        use looklab_model::LookDocument;
        use looklab_model::file::identity;
        use looklab_schema::SimKey;
        use looklab_trust::{GateInput, TrustParams, gate_release};

        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let mut config = WorkerConfig::new(&db, dir.path().join("blobs"));
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let transforms = dir.path().join("transforms");
        std::fs::create_dir_all(&transforms).expect("transform dir");
        std::fs::create_dir_all(&config.blobs).expect("blob dir");
        std::fs::write(
            transforms.join("fujifilm-x-t5.yaml"),
            "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
",
        )
        .expect("transform file");
        config.transforms = transforms;
        let family = LookId::new("classic-chrome").expect("family");
        let target = FamilyTargetId {
            family: family.clone(),
            version: TargetVersion::new(1).expect("version"),
        };
        let body = UploadBodyId::new(NATIVE_BODY).expect("body");
        let sim = SimKey::new("classic_chrome").expect("sim");
        let realization = BodyRealizationId {
            body: body.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: sim.clone(),
        };
        let resources = crate::body::DataDir::new(config.data.clone())
            .load(&body)
            .expect("body resources");
        let epoch = resources
            .schema
            .epochs
            .iter()
            .find(|epoch| epoch.id == 1)
            .expect("epoch");
        let look = Look::colorimetric();

        let release = ReleaseRecord {
            version: 1,
            gauge: 1.0,
            gauge_convention: GaugeConvention::Relative,
            anchor: 1,
            clip_k: NATIVE_CLIP_K,
            output_space: RgbSpace::Srgb,
            probes: native_release_probes(&native_probe_indices(&look)),
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate_release(&TrustParams::default(), &GateInput::default())),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            gauge_designation: None,
            provenance: ProvenanceSummary::default(),
            created_at: 0,
        };
        let release_artifact = store_artifact(
            &config,
            RELEASE_ARTIFACT,
            &serde_json::to_vec(&release).expect("release"),
        )
        .expect("release artifact");
        let manifest = serde_json::to_string(&vec![release_artifact]).expect("manifest");
        {
            let mut conn = pool.acquire().await.expect("connection");
            sqlx::query(
                "INSERT INTO look_versions (id, look, version, status, created_at)
                 VALUES ('classic-chrome-1', 'classic-chrome', 1, 'provisional', 0)",
            )
            .execute(&mut *conn)
            .await
            .expect("look version");
            sqlx::query(
                "INSERT INTO version_manifests (look_version_id, artifacts, created_at)
                 VALUES ('classic-chrome-1', ?, 0)",
            )
            .bind(&manifest)
            .execute(&mut *conn)
            .await
            .expect("manifest");
            model_store::record_target_eligibility(
                &mut conn,
                &looklab_schema::TargetEligibility {
                    id: looklab_schema::EligibilitySnapshotId::from_digest([0; 32]),
                    target: looklab_schema::PublishedTargetId {
                        look: family.clone(),
                        version: target.version,
                    },
                    basis: looklab_schema::TargetBasis::NativeFamily,
                    artifacts: Vec::new(),
                    base_pin: None,
                    support_uncertainty_source: None,
                    status: looklab_schema::TargetEligibilityStatus::Eligible,
                    reasons: Vec::new(),
                    dependencies: Vec::new(),
                },
                0,
            )
            .await
            .expect("target eligibility");
        }

        let look_bytes = LookDocument::from_look(
            identity(family.as_str(), "1.0.0").expect("identity"),
            look.clone(),
        )
        .expect("look document")
        .encode()
        .expect("look bytes");
        let look_binding =
            store_binding(&config, &look_bytes, ArtifactRole::Look).expect("look binding");

        let transform = InputTransform::prior(
            TransformBodyId::new(NATIVE_BODY).expect("transform body"),
            TransformVersion::new(1),
            BodyPrior {
                source: A0Source::Ssf,
                a0_a: Mat3::IDENTITY,
                a0_d65: Mat3::IDENTITY,
            },
        );
        let (match_stage, body_state_stage, firmware) = match stage {
            RealizationStage::Native => (MatchStage::Native, BodyStateStage::Native, Vec::new()),
            RealizationStage::Recipe => (
                MatchStage::Published,
                BodyStateStage::Published,
                vec![(
                    FamilyFirmwareId {
                        family: family.clone(),
                        firmware: FirmwareId::new(body.clone(), realization.epoch, NATIVE_FIRMWARE)
                            .expect("firmware id"),
                    },
                    [0.2, -0.05],
                )],
            ),
        };
        let params = match_params(
            &body,
            match_stage,
            &transform,
            &[looklab_fit::ExposureOffset {
                mode: ExposureModeId(0),
                offset: NATIVE_PINNED_EXPOSURE_EV,
            }],
            &[],
            &native_modes(),
        )
        .expect("match params");
        let transform_binding = store_binding(
            &config,
            &serde_json::to_vec(&transform).expect("transform"),
            ArtifactRole::InputTransform,
        )
        .expect("transform binding");
        let params_binding = store_binding(
            &config,
            &serde_json::to_vec(&params).expect("params"),
            ArtifactRole::BodyRealizationParams,
        )
        .expect("params binding");
        let gauge_binding =
            store_binding(&config, b"{}", ArtifactRole::Gauge).expect("gauge binding");
        let gauge_hash = gauge_binding.sha256;

        let observed_look = if let Some((_, offset)) = firmware.first() {
            looklab_fit::firmware_look(&look, *offset)
        } else {
            look
        };
        let evidence =
            native_evidence(&pool, &config, epoch, &observed_look, observed_exposure_ev).await;

        let mut conn = pool.acquire().await.expect("connection");
        let body_state_version =
            model_store::reserve_body_state(&mut conn, &body, body_state_stage, 0)
                .await
                .expect("body state reservation");
        model_store::insert_body_state(
            &mut conn,
            &BodyStateRecord {
                body: body.clone(),
                version: body_state_version,
                stage: body_state_stage,
                pins: BodyStatePins {
                    profile: None,
                    input_transform: transform_binding,
                    body_params: params_binding,
                    gauge: gauge_binding,
                },
                dependencies: Vec::new(),
            },
            &[],
            0,
        )
        .await
        .expect("body state");

        let warm = RealizationWarmStart {
            clip_k: NATIVE_CLIP_K,
            nuisances: Vec::new(),
            damping: 1e-3,
            response: None,
            coefficients: Vec::new(),
        };
        let member = ScopeMember {
            body: body.clone(),
            realization: realization.clone(),
            scope: EvidenceScope::Seed,
            admission: None,
        };
        let version = persist_one_revision(
            &mut conn,
            &config,
            &member,
            &target,
            stage,
            RealizationEstimator::ComponentJoint,
            RealizationStatus::Candidate,
            CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            body_state_version,
            1,
            gauge_hash,
            std::slice::from_ref(&look_binding),
            &warm,
            None,
            None,
            &firmware,
            &evidence.membership,
            &[],
            NATIVE_CLIP_K,
            &[],
            0,
        )
        .await
        .expect("realization revision");
        let candidate = looklab_schema::BodyRealizationVersionId {
            realization: realization.clone(),
            version,
            target: target.clone(),
        };
        drop(conn);

        let subject = ModelSubject::BodyRealization {
            realization: realization.clone(),
        };
        crate::model_assessment::enqueue_candidate_pool(
            &pool,
            &subject,
            &ModelVersionId::BodyRealization {
                realization: candidate.clone(),
            },
            crate::clock::now_unix(),
        )
        .await
        .expect("assessment enqueued");
        let claimed =
            crate::jobs::claim(&pool, 60, crate::clock::now_unix(), crate::jobs::Lane::All)
                .await
                .expect("claim")
                .expect("queued assessment");
        let JobPayload::ModelAssessment { request } =
            claimed.payload().expect("assessment payload")
        else {
            panic!("the queued job is not a model assessment");
        };
        let ownership = claimed.ownership();
        crate::model_assessment::run(&pool, &config, &request, &ownership)
            .await
            .expect("assessment runs");
        let mut conn = pool.acquire().await.expect("connection");
        let report = model_store::reports(&mut conn)
            .await
            .expect("reports")
            .into_iter()
            .map(|stored| stored.report)
            .find(|report| report.subject == subject)
            .expect("realization report");
        drop(conn);
        let controls: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_current_projections
             WHERE subject_key = ? AND capability = 'controls_matching'",
        )
        .bind(subject.key().as_str())
        .fetch_one(&pool)
        .await
        .expect("controls projections");
        assert_eq!(controls, 0);
        let queued_scoring: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE kind = 'consistency_score' AND status = 'queued'",
        )
        .fetch_one(&pool)
        .await
        .expect("queued scoring");
        (
            report,
            evidence,
            usize::try_from(queued_scoring).expect("count"),
        )
    }

    #[tokio::test]
    async fn a_native_assessment_fails_when_the_pinned_exposure_offset_is_not_in_the_evidence() {
        let (report, evidence, queued_scoring) =
            native_assessment(0.0, RealizationStage::Native).await;
        assert_eq!(report.capability, QualificationCapability::NativePrediction);
        assert_eq!(
            report.outcome,
            AssessmentOutcome::Fail,
            "limitations: {:?}; evidence requests: {:?}",
            report.limitations,
            report.evidence_requests,
        );
        let scope = report.scope;
        assert_eq!(scope.points.len(), 1);
        assert_eq!(scope.points[0].settings, evidence.default_combination);
        assert!(
            !scope
                .points
                .iter()
                .any(|point| point.settings == evidence.nondefault_combination)
        );
        assert_eq!(
            queued_scoring, 0,
            "a failed assessment selects nothing to rescore"
        );
    }

    #[tokio::test]
    async fn a_native_assessment_passes_on_supported_default_evidence_without_a_crm() {
        let (report, evidence, queued_scoring) =
            native_assessment(NATIVE_PINNED_EXPOSURE_EV, RealizationStage::Native).await;
        assert_eq!(report.capability, QualificationCapability::NativePrediction);
        assert_eq!(
            report.outcome,
            AssessmentOutcome::Pass,
            "limitations: {:?}; evidence requests: {:?}",
            report.limitations,
            report.evidence_requests,
        );
        let scope = report.scope;
        assert_eq!(scope.points.len(), 1);
        assert_eq!(scope.points[0].settings, evidence.default_combination);
        assert_eq!(scope.points[0].firmware, Some(evidence.firmware.clone()));
        assert_eq!(scope.points[0].wb_mode, Some(evidence.wb_mode.clone()));
        assert!(
            !scope
                .points
                .iter()
                .any(|point| point.settings == evidence.nondefault_combination)
        );
        assert_eq!(
            queued_scoring, 1,
            "a first qualified selection queues one rescoring of the realization's pool"
        );
    }

    #[tokio::test]
    async fn a_published_revision_without_a_crm_assesses_only_reference_settings() {
        use looklab_schema::MetricKey;

        let (report, evidence, queued_scoring) =
            native_assessment(NATIVE_PINNED_EXPOSURE_EV, RealizationStage::Recipe).await;
        assert_eq!(report.capability, QualificationCapability::ControlsMatching);
        assert_eq!(
            report.outcome,
            AssessmentOutcome::InsufficientEvidence,
            "limitations: {:?}; evidence requests: {:?}",
            report.limitations,
            report.evidence_requests,
        );
        assert!(report.scope.defaults_assessed);
        assert_eq!(report.scope.points.len(), 1);
        assert_eq!(
            report.scope.points[0].settings,
            evidence.default_combination
        );
        assert!(
            !report
                .scope
                .points
                .iter()
                .any(|point| point.settings == evidence.nondefault_combination)
        );
        assert!(
            report
                .metrics
                .get(MetricKey::MedianDePostClip)
                .expect("reference error")
                < 1e-3
        );
        assert_eq!(queued_scoring, 0);
    }
}

#[cfg(test)]
mod release_changelog_tests {
    use std::collections::HashMap;

    use super::*;
    use crate::body::DataDir;
    use crate::db::{
        ContributionIntent, ContributionRow, ContributionStatus, CredentialInfo, ImageRow,
    };
    use crate::pool::{EvidenceEligibility, EvidenceObservation, PhysicalContext};
    use crate::weights::{WeightedFamily, WeightedImage};
    use looklab_color::Mat3;
    use looklab_fit::synth::{SynthConfig, dataset as synth_dataset};
    use looklab_meta::SanitizedMetadata;
    use looklab_model::{Look, LookDocument};
    use looklab_samples::SampleSet;
    use looklab_schema::{
        Applicability, BodyId as SchemaBodyId, ControlEpochId, FamilyHead, FirmwareId,
        FirmwareVersion, ImageRef, SimKey, WbModeKey,
    };
    use looklab_trust::{
        CaptureTuple, DriftGateReport, EffectiveContributorId, GateReference, GateReport, Region,
        RegionCoverage, RootGateReport, Tier,
    };
    use looklab_upload::{
        BodyId as UploadBodyId, CommunitySnapshotVersion, ContributionKind, ControlSettings,
        LookSlug, RenderClass,
    };
    use sqlx::SqlitePool;
    use tempfile::TempDir;

    const LOOK: &str = "classic-chrome";
    const BODY: &str = "fujifilm/x-t5";
    const SECOND_BODY: &str = "fujifilm/x-t4";
    const SIM: &str = "classic_chrome";
    const TRANSFORM: &str = "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
";

    struct Fixture {
        _dir: TempDir,
        pool: SqlitePool,
        config: WorkerConfig,
        publish: crate::publish::PublishConfig,
        family: LookSlug,
        family_id: LookId,
        body: UploadBodyId,
        realization: BodyRealizationId,
        job: JobId,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("looklab.sqlite3");
        let pool = looklab_server::open_database(&db).await.expect("database");
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(&blobs).expect("blob dir");
        let mut config = WorkerConfig::new(db.clone(), blobs.clone());
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        config.snapshot_dir = config.data.join("community");
        config.transforms = dir.path().join("transforms");
        std::fs::create_dir_all(&config.transforms).expect("transform dir");
        std::fs::write(config.transforms.join("fujifilm-x-t5.yaml"), TRANSFORM)
            .expect("x-t5 transform");
        std::fs::write(config.transforms.join("fujifilm-x-t4.yaml"), TRANSFORM)
            .expect("x-t4 transform");
        let job = JobId::new();
        sqlx::query(
            "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
             VALUES (?, 'nightly_refit', '{}', 'running', 0, 0, 0)",
        )
        .bind(job.as_str())
        .execute(&pool)
        .await
        .expect("job");
        let family = LookSlug::try_from(LOOK.to_owned()).expect("family slug");
        let family_id = LookId::new(LOOK).expect("family id");
        let body = UploadBodyId::new(BODY).expect("body");
        let realization = BodyRealizationId {
            body: SchemaBodyId::new(BODY).expect("schema body"),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new(SIM).expect("sim"),
        };
        let publish = crate::publish::PublishConfig {
            db,
            blobs,
            data: config.data.clone(),
            manuals: config.data.join("manuals"),
            snapshot_dir: config.snapshot_dir.clone(),
            transforms: config.transforms.clone(),
            out: dir.path().join("site"),
        };
        Fixture {
            _dir: dir,
            pool,
            config,
            publish,
            family,
            family_id,
            body,
            realization,
            job,
        }
    }

    fn facts(images: &[(&str, u32, Tier, f64, usize)]) -> ReleaseFacts {
        ReleaseFacts {
            images: images
                .iter()
                .map(
                    |(id, contributor, tier, weight, duplicates)| ChangelogImage {
                        image: ImageId::parse(id).expect("image id"),
                        contributor: *contributor,
                        tier: *tier,
                        weight: *weight,
                        duplicates: *duplicates,
                    },
                )
                .collect(),
            bodies: vec![(BODY.to_owned(), 1)],
            transforms: vec![(BODY.to_owned(), 3)],
        }
    }

    fn image_dependencies(facts: &ReleaseFacts) -> Vec<DependencyRef> {
        facts
            .images
            .iter()
            .map(|image| {
                DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(
                        &ImageRef::new(image.image.as_str()).expect("image reference"),
                    ),
                )
            })
            .collect()
    }

    fn gate() -> GateReport {
        let root = |reference| RootGateReport {
            reference,
            probes: 8,
            median: 0.12,
            median_reference: 0.10,
            median_allowance: 0.30,
            p95: 0.23,
            p95_reference: 0.20,
            p95_allowance: 0.50,
            pass: true,
        };
        let drift = |reference| DriftGateReport {
            reference,
            floor: 0.75,
            ceiling: 2.0,
            gated: 12,
            carried: 0,
            allowed_over_bound: 0,
            over_ceiling: Vec::new(),
            over_bound: Vec::new(),
            pre_clip_over_ceiling: Vec::new(),
            hue_over_ceiling: Vec::new(),
            p95_ratio: 0.42,
            pass: true,
        };
        GateReport {
            kind: looklab_trust::GateKind::Release,
            root_previous: root(GateReference::Previous),
            root_anchor: root(GateReference::Anchor),
            drift_previous: drift(GateReference::Previous),
            drift_anchor: drift(GateReference::Anchor),
            coverage_changes: Vec::new(),
            supported_regressions: Vec::new(),
            violations: Vec::new(),
            passed: true,
        }
    }

    fn release_record(version: u32, anchor: u32) -> ReleaseRecord {
        ReleaseRecord {
            version,
            gauge: 1.0,
            gauge_convention: GaugeConvention::Relative,
            anchor,
            clip_k: 0.03,
            output_space: looklab_fit::RgbSpace::Srgb,
            probes: Vec::new(),
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate()),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            gauge_designation: None,
            provenance: ProvenanceSummary::default(),
            created_at: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish(
        fixture: &Fixture,
        version: u32,
        head: Option<FamilyHead>,
        facts: &ReleaseFacts,
        anchor: u32,
        observed_anchor: Option<u32>,
        moderator_note: Option<&str>,
        now: i64,
    ) {
        publish_as(
            fixture,
            version,
            head,
            facts,
            observed_anchor,
            moderator_note,
            now,
            PlanKind::Seed,
            &release_record(version, anchor),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_as(
        fixture: &Fixture,
        version: u32,
        head: Option<FamilyHead>,
        facts: &ReleaseFacts,
        observed_anchor: Option<u32>,
        moderator_note: Option<&str>,
        now: i64,
        kind: PlanKind,
        release: &ReleaseRecord,
    ) {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let target = model_store::reserve_family_version(&mut conn, &fixture.family_id, now)
            .await
            .expect("reserve");
        assert_eq!(target.version.get(), version);
        if let Some(note) = moderator_note {
            sqlx::query("UPDATE look_versions SET changelog = ? WHERE look = ? AND version = ?")
                .bind(note)
                .bind(LOOK)
                .bind(i64::from(version))
                .execute(&mut *conn)
                .await
                .expect("moderator changelog");
        }
        let dependencies = image_dependencies(facts);
        let snapshot = model_store::observe_dependency_snapshot(&mut conn, &dependencies, now)
            .await
            .expect("snapshot");
        drop(conn);
        let plan = FamilyPlan {
            family: fixture.family.clone(),
            family_id: fixture.family_id.clone(),
            head,
            kind,
            members: vec![ScopeMember {
                body: fixture.body.clone(),
                realization: fixture.realization.clone(),
                scope: EvidenceScope::Experimental,
                admission: None,
            }],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        let look_identity = identity(LOOK, &format!("{version}.0.0")).expect("look identity");
        let document =
            LookDocument::from_look(look_identity, Look::colorimetric()).expect("document");
        let document_bytes = document.encode().expect("encode");
        let safety = CandidateSafety {
            numerical: SafetyCheck::Passed,
            release_gates: SafetyCheck::Passed,
        };
        let ownership = JobOwnership {
            id: fixture.job.clone(),
            attempts: 0,
        };
        let server_job = ownership.server_id();
        let job_lease = lease(&ownership, &server_job);
        let mut tx = model_store::begin_immediate(&fixture.pool)
            .await
            .expect("transaction");
        publish_target(
            &mut tx,
            &fixture.config,
            &plan,
            &target,
            &document,
            &document_bytes,
            release,
            facts,
            &RootData::default(),
            &dependencies,
            &snapshot,
            observed_anchor,
            &job_lease,
            PendingGeneration::new(0),
            safety,
            now,
        )
        .await
        .expect("publish");
        tx.commit().await.expect("commit");
    }

    /// Records a published family version directly, so a fixture can represent
    /// histories production records in other ways. A clean headless restoration
    /// records the restored subject and its closure without a family head row;
    /// a version published before closures were recorded has neither. Recorded
    /// dependency history is append-only, so a fixture builds the state it needs
    /// instead of erasing recorded facts.
    async fn record_published_version(
        fixture: &Fixture,
        version: u32,
        closure: Option<&ReleaseFacts>,
        now: i64,
    ) -> FamilyTargetId {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let target = model_store::reserve_family_version(&mut conn, &fixture.family_id, now)
            .await
            .expect("reserve");
        assert_eq!(target.version.get(), version);
        sqlx::query("UPDATE look_versions SET status = 'published' WHERE look = ? AND version = ?")
            .bind(LOOK)
            .bind(i64::from(version))
            .execute(&mut *conn)
            .await
            .expect("published version");
        model_store::record_subject_revision(
            &mut conn,
            &SubjectKey::for_family(&fixture.family_id),
            version,
            model_store::SubjectRevisionRole::Target,
            None,
            None,
            now,
        )
        .await
        .expect("accepted version");
        if let Some(facts) = closure {
            for dependency in image_dependencies(facts) {
                let generation = model_store::register_dependency(&mut conn, &dependency, now)
                    .await
                    .expect("dependency generation");
                sqlx::query(
                    "INSERT INTO model_dependencies
                     (owner_kind, owner_id, kind, target, required, generation)
                     VALUES ('family_head', ?, ?, ?, ?, ?)",
                )
                .bind(target.to_key())
                .bind(dependency.kind.as_str())
                .bind(dependency.target.as_str())
                .bind(if dependency.required { 1 } else { 0 })
                .bind(i64::try_from(generation).unwrap_or(i64::MAX))
                .execute(&mut *conn)
                .await
                .expect("head closure");
            }
        }
        model_store::release_reserved_version(
            &mut conn,
            &SubjectKey::for_family(&fixture.family_id),
        )
        .await
        .expect("release reservation");
        target
    }

    async fn changelog(pool: &SqlitePool, version: u32) -> Option<String> {
        sqlx::query_scalar("SELECT changelog FROM look_versions WHERE look = ? AND version = ?")
            .bind(LOOK)
            .bind(i64::from(version))
            .fetch_one(pool)
            .await
            .expect("changelog")
    }

    async fn status(pool: &SqlitePool, version: u32) -> String {
        sqlx::query_scalar("SELECT status FROM look_versions WHERE look = ? AND version = ?")
            .bind(LOOK)
            .bind(i64::from(version))
            .fetch_one(pool)
            .await
            .expect("status")
    }

    async fn manifest(pool: &SqlitePool, version: u32) -> String {
        sqlx::query_scalar(
            "SELECT m.artifacts FROM version_manifests m
             JOIN look_versions v ON v.id = m.look_version_id
             WHERE v.look = ? AND v.version = ?",
        )
        .bind(LOOK)
        .bind(i64::from(version))
        .fetch_one(pool)
        .await
        .expect("manifest")
    }

    fn look_page(site: &looklab_publish::SiteData) -> &looklab_publish::LookPage {
        site.looks
            .iter()
            .find(|look| look.slug.as_str() == LOOK)
            .expect("look page")
    }

    fn page_version<'a>(
        page: &'a looklab_publish::LookPage,
        version: &str,
    ) -> &'a looklab_publish::LookVersionPage {
        page.versions
            .iter()
            .find(|entry| entry.version().as_str() == version)
            .expect("version page")
    }

    #[test]
    fn release_summary_aggregates_tiers_duplicates_and_additions_without_identifiers() {
        let v1_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            (
                "00000000-0000-4000-8000-000000000002",
                4,
                Tier::Endorsed,
                1.5,
                1,
            ),
            ("00000000-0000-4000-8000-000000000004", 2, Tier::New, 0.5, 1),
        ]);

        // An initial release reports every used image as added, tier by tier,
        // with duplicate re-renders collapsed into their representative.
        let initial = summarize_release(&v1_facts, None);
        assert_eq!(initial.used, 3);
        assert_eq!(initial.used_by_tier, [1, 1, 1]);
        assert_eq!(initial.merged, 1);
        assert_eq!(initial.added, Some(3));
        assert_eq!(initial.added_by_tier, initial.used_by_tier);
        assert_eq!(initial.contributors, vec![(7, 2.0), (4, 1.5), (2, 0.5)]);

        // A later release keeps the used totals separate from the additions:
        // only images absent from the previous closure are new.
        let previous = PreviousRelease {
            version: 1,
            images: Some(
                [
                    "00000000-0000-4000-8000-000000000001".to_owned(),
                    "00000000-0000-4000-8000-000000000004".to_owned(),
                ]
                .into(),
            ),
        };
        let v2_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            ("00000000-0000-4000-8000-000000000003", 5, Tier::New, 1.0, 1),
            ("00000000-0000-4000-8000-000000000004", 2, Tier::New, 0.5, 1),
        ]);
        let later = summarize_release(&v2_facts, Some(&previous));
        assert_eq!(later.used, 3);
        assert_eq!(later.used_by_tier, [2, 0, 1]);
        assert_eq!(later.added, Some(1));
        assert_eq!(later.added_by_tier, [1, 0, 0]);
        assert_eq!(later.merged, 1);
        assert_eq!(later.contributors, vec![(7, 2.0), (5, 1.0), (2, 0.5)]);

        // Without a recorded previous closure, additions are unknowable.
        let unrecorded = PreviousRelease {
            version: 1,
            images: None,
        };
        assert_eq!(summarize_release(&v2_facts, Some(&unrecorded)).added, None);

        // The rendered changelog names no image, credential, serial or HMAC.
        let rendered = release_changelog(
            &release_record(1, 1),
            &v1_facts,
            None,
            GateComparisons::default(),
        );
        for image in [
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000004",
        ] {
            assert!(!rendered.contains(image), "image id leaked: {rendered}");
        }
        assert!(
            !rendered.contains("credential")
                && !rendered.contains("serial")
                && !rendered.contains("hmac"),
            "private identifiers leaked: {rendered}"
        );
    }

    #[test]
    fn release_gate_metrics_report_only_the_comparisons_performed() {
        let facts = facts(&[(
            "00000000-0000-4000-8000-000000000001",
            7,
            Tier::Seeder,
            2.0,
            2,
        )]);
        let previous = PreviousRelease {
            version: 1,
            images: Some(["00000000-0000-4000-8000-000000000001".to_owned()].into()),
        };
        // The predecessor is also the anchor.
        let release = release_record(2, 1);

        // A headless restoration gates against the candidate itself, so only
        // the anchor comparison is real; the predecessor still supplies additions.
        let headless = release_changelog(
            &release,
            &facts,
            Some(&previous),
            GateComparisons {
                previous: false,
                anchor: true,
            },
        );
        assert!(
            headless.contains("vs anchor"),
            "the performed anchor comparison is reported: {headless}"
        );
        assert!(
            !headless.contains("vs previous"),
            "the self baseline is not labelled as the previous release: {headless}"
        );
        assert!(
            headless.contains("Added since version 1"),
            "the evidence predecessor still supplies additions: {headless}"
        );

        // With a real predecessor both comparisons were performed, even when the
        // predecessor is also the anchor.
        let both = release_changelog(
            &release,
            &facts,
            Some(&previous),
            GateComparisons {
                previous: true,
                anchor: true,
            },
        );
        assert!(both.contains("vs previous"), "{both}");
        assert!(both.contains("vs anchor"), "{both}");
        assert!(both.contains("Added since version 1"), "{both}");

        // A genuine initial release performed neither comparison.
        let initial = release_changelog(
            &release_record(1, 1),
            &facts,
            None,
            GateComparisons::default(),
        );
        assert!(
            initial.contains("no previous or anchor comparison"),
            "{initial}"
        );
    }

    async fn credential_row(fixture: &Fixture, tier: &str, public_key: &str) -> CredentialId {
        let id = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials
             (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
             VALUES (?, ?, ?, ?, '[]', 1.2, 0, 'active')",
        )
        .bind(id.as_str())
        .bind(public_key.as_bytes())
        .bind(format!(r#"{{"public_key":"{public_key}"}}"#))
        .bind(tier)
        .execute(&fixture.pool)
        .await
        .expect("credential");
        id
    }

    async fn grant_unrestricted_seeder(fixture: &Fixture, subject: &CredentialId) {
        sqlx::query(
            "INSERT INTO grants
             (id, subject_credential, role_or_tier, scope, granted_by, reason, granted_at)
             VALUES (?, ?, 'seeder', NULL, 'fixture', 'fixture', 0)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(subject.as_str())
        .execute(&fixture.pool)
        .await
        .expect("grant");
    }

    async fn endorse_out_of_scope(
        fixture: &Fixture,
        issuer: &CredentialId,
        subject: &CredentialId,
    ) {
        sqlx::query(
            "INSERT INTO endorsements
             (id, issuer_credential, subject_credential, scope, reason, evidence_refs, issued_at)
             VALUES (?, ?, ?, ?, 'fixture', '[]', 0)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(issuer.as_str())
        .bind(subject.as_str())
        .bind(r#"{"rules":[{"body":"fujifilm/x-t4","look":null}]}"#)
        .execute(&fixture.pool)
        .await
        .expect("endorsement");
    }

    async fn load_credential(fixture: &Fixture, id: &CredentialId) -> CredentialInfo {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        crate::db::credential_conn(&mut conn, id)
            .await
            .expect("credential info")
    }

    struct ImageSpec {
        image: &'static str,
        credential: CredentialInfo,
        intent: ContributionIntent,
        physical_wb: Option<WbModeKey>,
        exposure: ExposureModeId,
        outcome: Option<ImageOutcome>,
        serial_hmac: Option<[u8; 32]>,
        samples: SampleSet,
    }

    fn pool_image(
        spec: ImageSpec,
        body: &UploadBodyId,
        realization: &BodyRealizationId,
        epoch: u32,
    ) -> PoolImage {
        let firmware = FirmwareId {
            body: body.clone(),
            epoch: ControlEpochId::new(epoch),
            version: "1.50".parse::<FirmwareVersion>().expect("firmware"),
        };
        let contribution = ContributionRow {
            id: ContributionId::new(),
            credential: spec.credential.id.clone(),
            kind: ContributionKind::Library,
            intent: spec.intent,
            target_look: (spec.intent == ContributionIntent::Recipe)
                .then(|| LookSlug::try_from(LOOK.to_owned()).expect("look slug")),
            body: body.clone(),
            firmware: "1.50".to_owned(),
            sim_key: SIM.to_owned(),
            settings: ControlSettings::new(Vec::new()).expect("settings"),
            render_class: RenderClass::Colour,
            deferred_until: None,
            community_snapshot_version: CommunitySnapshotVersion::SHIPPED,
            serial_hmac: spec.serial_hmac,
            status: ContributionStatus::Pending,
            created_at: 0,
        };
        let n_samples = spec.samples.n();
        let image = ImageRow {
            id: ImageId::parse(spec.image).expect("image id"),
            contribution: contribution.id.clone(),
            samples_hash: [0; 32],
            n_samples: i64::try_from(n_samples).expect("samples"),
            meta_json: "{}".to_owned(),
            duplicate_of: None,
            status: spec.outcome,
        };
        let role = match spec.intent {
            ContributionIntent::Native => EvidenceRole::Native,
            ContributionIntent::Recipe => EvidenceRole::Recipe,
            ContributionIntent::Card => unreachable!("card renders carry no fit weight"),
        };
        PoolImage {
            image,
            contribution,
            credential: spec.credential.clone(),
            contributor: EffectiveContributorId::from(spec.credential.trust),
            samples: spec.samples.into(),
            transform: Mat3::IDENTITY,
            realization: realization.clone(),
            physical: spec
                .physical_wb
                .map(|wb_mode| PhysicalContext { firmware, wb_mode }),
            epoch,
            settings: Settings::new(),
            setting_source: BTreeMap::new(),
            exposure_mode: spec.exposure,
            outcome: spec.outcome,
            capture: CaptureTuple::from_metadata(&SanitizedMetadata {
                make: None,
                model: None,
                firmware: None,
                lens_model: None,
                focal_length: None,
                iso: None,
                shutter: None,
                aperture: None,
                exposure_compensation: None,
                as_shot_wb: None,
                capture_month: None,
                software: None,
                render_tag: None,
                render_tag_malformed: false,
                look: None,
            })
            .expect("capture tuple"),
            coverage: Some(
                RegionCoverage::uniform([Region::new(0, 0).expect("region")]).expect("coverage"),
            ),
            axes: Vec::new().into(),
            admitted: vec![true; n_samples].into(),
            clip_fraction: 0.0,
            role,
            eligibility: EvidenceEligibility::Eligible,
        }
    }

    fn pool(
        fixture: &Fixture,
        body: &UploadBodyId,
        realization: &BodyRealizationId,
        images: Vec<PoolImage>,
    ) -> LookPool {
        let data = DataDir::new(fixture.config.data.clone());
        let resources = data.load(body).expect("body resources");
        let transforms = TransformDir::new(fixture.config.transforms.clone())
            .load(body)
            .expect("body transforms");
        LookPool {
            body: body.clone(),
            look: fixture.family.clone(),
            realization: realization.clone(),
            resources,
            transforms,
            images,
            snapshot_version: CommunitySnapshotVersion::new(0),
            data,
            observation: EvidenceObservation {
                snapshot_version: CommunitySnapshotVersion::new(0),
                dependencies: Vec::new(),
                root_admissions: Vec::new(),
                identity_links: Vec::new(),
                native_contributors: BTreeMap::new(),
                published_contributors: BTreeMap::new(),
            },
        }
    }

    fn training_partition(pool: &LookPool) -> Partition {
        let training_groups = pool
            .images
            .iter()
            .map(|image| evidence_group(image).expect("evidence group"))
            .collect();
        Partition {
            assessment: BTreeSet::new(),
            training_groups,
        }
    }

    fn weighted_image(
        image: &str,
        body: &UploadBodyId,
        look_weight: f64,
        body_weight: f64,
        native_body_weight: f64,
        duplicates: usize,
        outcome: Option<ImageOutcome>,
    ) -> WeightedImage {
        WeightedImage {
            image: ImageId::parse(image).expect("image id"),
            body: body.clone(),
            look_weight,
            body_weight,
            native_body_weight,
            per_region: BTreeMap::from([(
                Region::new(0, 0).expect("region"),
                look_weight.max(1.0),
            )]),
            duplicates,
            native_body_duplicates: duplicates,
            outcome,
        }
    }

    #[tokio::test]
    async fn admitted_facts_follow_the_producer_scope_filters_and_look_weights() {
        const IMAGES: [&str; 7] = [
            "00000000-0000-4000-8000-000000000011",
            "00000000-0000-4000-8000-000000000012",
            "00000000-0000-4000-8000-000000000013",
            "00000000-0000-4000-8000-000000000014",
            "00000000-0000-4000-8000-000000000015",
            "00000000-0000-4000-8000-000000000016",
            "00000000-0000-4000-8000-000000000017",
        ];
        let fixture = fixture().await;
        let issuer = credential_row(&fixture, "new", "ISSUER-PUBLIC-KEY").await;
        let seeder = credential_row(&fixture, "seeder", "SEEDER-PUBLIC-KEY").await;
        let endorsed = credential_row(&fixture, "endorsed", "ENDORSED-PUBLIC-KEY").await;
        grant_unrestricted_seeder(&fixture, &seeder).await;
        endorse_out_of_scope(&fixture, &issuer, &endorsed).await;
        let seeder = load_credential(&fixture, &seeder).await;
        let endorsed = load_credential(&fixture, &endorsed).await;
        assert_eq!(seeder.tier, Tier::Seeder);
        assert_eq!(endorsed.tier, Tier::Endorsed);
        assert!(
            endorsed.scope.is_some(),
            "the endorsement records a scope that excludes this family"
        );

        let second_body = UploadBodyId::new(SECOND_BODY).expect("second body");
        let second_realization = BodyRealizationId {
            body: SchemaBodyId::new(SECOND_BODY).expect("schema body"),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new(SIM).expect("sim"),
        };
        let synth = synth_dataset(&SynthConfig {
            seed: 7,
            images: IMAGES.len(),
            samples_per_image: 24,
            ..SynthConfig::default()
        });
        let samples = |index: usize| SampleSet::clone(synth.images[index].samples.as_ref());
        let wb = WbModeKey::new("Daylight").expect("wb mode");
        let hmac = [0x42u8; 32];
        let first_images = vec![
            pool_image(
                ImageSpec {
                    image: IMAGES[0],
                    credential: seeder.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: Some(wb.clone()),
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: Some(hmac),
                    samples: samples(0),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
            pool_image(
                ImageSpec {
                    image: IMAGES[1],
                    credential: endorsed.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: Some(wb.clone()),
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: None,
                    samples: samples(1),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
            pool_image(
                ImageSpec {
                    image: IMAGES[2],
                    credential: seeder.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: Some(wb.clone()),
                    exposure: ExposureModeId(0),
                    outcome: Some(ImageOutcome::DownWeighted),
                    serial_hmac: None,
                    samples: samples(2),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
            // No observed WB mode: the family fit cannot use it.
            pool_image(
                ImageSpec {
                    image: IMAGES[3],
                    credential: seeder.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: None,
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: None,
                    samples: samples(3),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
            // An exposure mode the epoch does not declare.
            pool_image(
                ImageSpec {
                    image: IMAGES[4],
                    credential: seeder.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: Some(wb.clone()),
                    exposure: ExposureModeId(99),
                    outcome: None,
                    serial_hmac: None,
                    samples: samples(4),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
            // A recipe render enters the body stage but is not native evidence.
            pool_image(
                ImageSpec {
                    image: IMAGES[5],
                    credential: seeder.clone(),
                    intent: ContributionIntent::Recipe,
                    physical_wb: Some(wb.clone()),
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: None,
                    samples: samples(5),
                },
                &fixture.body,
                &fixture.realization,
                1,
            ),
        ];
        let second_images = vec![pool_image(
            ImageSpec {
                image: IMAGES[6],
                credential: seeder.clone(),
                intent: ContributionIntent::Native,
                physical_wb: Some(wb.clone()),
                exposure: ExposureModeId(0),
                outcome: None,
                serial_hmac: None,
                samples: samples(6),
            },
            &second_body,
            &second_realization,
            1,
        )];
        let first_pool = pool(&fixture, &fixture.body, &fixture.realization, first_images);
        let second_pool = pool(&fixture, &second_body, &second_realization, second_images);
        let member = ScopeMember {
            body: fixture.body.clone(),
            realization: fixture.realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let second_member = ScopeMember {
            body: second_body.clone(),
            realization: second_realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let members = vec![
            (member.clone(), first_pool.clone()),
            (second_member, second_pool.clone()),
        ];
        let weighted = WeightedFamily {
            images: vec![
                weighted_image(IMAGES[0], &fixture.body, 2.0, 1.0, 1.0, 2, None),
                weighted_image(IMAGES[1], &fixture.body, 1.0, 0.5, 0.5, 1, None),
                weighted_image(
                    IMAGES[2],
                    &fixture.body,
                    0.75,
                    0.25,
                    0.25,
                    3,
                    Some(ImageOutcome::DownWeighted),
                ),
                weighted_image(IMAGES[3], &fixture.body, 5.0, 5.0, 5.0, 1, None),
                weighted_image(IMAGES[4], &fixture.body, 4.0, 4.0, 4.0, 1, None),
                weighted_image(IMAGES[5], &fixture.body, 0.0, 0.5, 0.0, 1, None),
                weighted_image(IMAGES[6], &second_body, 9.0, 9.0, 9.0, 1, None),
            ],
        };
        let contributors: HashMap<EffectiveContributorId, u32> = HashMap::from([
            (EffectiveContributorId::from(seeder.trust), 3),
            (EffectiveContributorId::from(endorsed.trust), 5),
        ]);
        let target = FamilyTargetId {
            family: fixture.family_id.clone(),
            version: TargetVersion::new(1).expect("v1"),
        };
        let targets = BTreeMap::from([
            (fixture.realization.clone(), target.clone()),
            (second_realization.clone(), target),
        ]);
        let partitions = BTreeMap::from([
            (
                (fixture.body.clone(), fixture.realization.clone()),
                training_partition(&first_pool),
            ),
            (
                (second_body.clone(), second_realization.clone()),
                training_partition(&second_pool),
            ),
        ]);
        let modes = body_modes_for_members(&members).expect("body modes");
        let BuiltBodies {
            bodies, admitted, ..
        } = build_bodies(
            &members,
            &weighted,
            &contributors,
            &targets,
            &partitions,
            &modes,
            true,
        )
        .expect("build bodies");

        let admitted_ids: BTreeSet<String> =
            admitted.iter().map(|image| image.image.as_str()).collect();
        for filtered in [IMAGES[3], IMAGES[4]] {
            assert!(
                !admitted_ids.contains(filtered),
                "the fit filters this image: {filtered}"
            );
        }
        assert!(admitted_ids.contains(IMAGES[6]));
        assert_eq!(admitted_ids.len(), 5);

        let facts = release_facts(&admitted, std::slice::from_ref(&member));
        assert_eq!(facts.bodies, vec![(BODY.to_owned(), 1)]);
        assert_eq!(facts.transforms, vec![(BODY.to_owned(), 1)]);
        let facts_by_id: BTreeMap<String, &ChangelogImage> = facts
            .images
            .iter()
            .map(|image| (image.image.as_str(), image))
            .collect();
        assert_eq!(facts_by_id.len(), 3);
        for excluded in [IMAGES[3], IMAGES[4], IMAGES[5], IMAGES[6]] {
            assert!(
                !facts_by_id.contains_key(excluded),
                "an excluded image reached the changelog facts: {excluded}"
            );
        }

        // The facts must be exactly what the returned hierarchical inputs carry:
        // the Look-stage trust weight and duplicate group, not the body weight.
        let mut member_hier = Vec::new();
        for body in &bodies {
            for realization in &body.realizations {
                if realization.id == fixture.realization {
                    member_hier.extend(realization.images.iter());
                }
            }
        }
        let member_admitted: Vec<&AdmittedImage> = admitted
            .iter()
            .filter(|image| image.realization == fixture.realization)
            .collect();
        assert_eq!(member_admitted.len(), member_hier.len());
        let mut expected = Vec::new();
        for (admitted_image, hier_image) in member_admitted.iter().zip(&member_hier) {
            let look = hier_image
                .image
                .stage_weights
                .look()
                .expect("the Look stage carries weights");
            assert_eq!(admitted_image.weight, look.trust_weight);
            assert_eq!(admitted_image.duplicates, look.duplicates);
            if admitted_image.native && look.trust_weight > 0.0 {
                expected.push((
                    admitted_image.image.as_str(),
                    look.trust_weight,
                    look.duplicates,
                    admitted_image.tier,
                    admitted_image.contributor,
                ));
            }
        }
        let mut actual: Vec<(String, f64, usize, Tier, u32)> = facts
            .images
            .iter()
            .map(|image| {
                (
                    image.image.as_str(),
                    image.weight,
                    image.duplicates,
                    image.tier,
                    image.contributor,
                )
            })
            .collect();
        expected.sort_by(|left, right| left.0.cmp(&right.0));
        actual.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(actual, expected);

        let down = facts_by_id.get(IMAGES[2]).expect("down-weighted image");
        assert_eq!(down.weight, 0.75);
        assert_eq!(down.duplicates, 3);
        let down_hier =
            member_hier
                .iter()
                .find(|image| {
                    image.image.stage_weights.look().is_some_and(|weights| {
                        weights.trust_weight == 0.75 && weights.duplicates == 3
                    })
                })
                .expect("the down-weighted image reaches the hierarchical input");
        assert_eq!(
            down_hier.image.trust_weight, 0.25,
            "the published body weight is not the Look weight the facts report"
        );
        assert_eq!(
            facts_by_id.get(IMAGES[1]).expect("out-of-scope image").tier,
            Tier::New,
            "an endorsed credential outside its scope counts as new"
        );
        assert_eq!(
            facts_by_id.get(IMAGES[0]).expect("seeder image").tier,
            Tier::Seeder
        );

        // Populated private values never reach the rendered changelog.
        let rendered = release_changelog(
            &release_record(1, 1),
            &facts,
            None,
            GateComparisons::default(),
        );
        for image in IMAGES {
            assert!(!rendered.contains(image), "image id leaked: {rendered}");
        }
        let mut private = vec![
            seeder.id.as_str().to_owned(),
            endorsed.id.as_str().to_owned(),
            seeder.trust.to_string(),
            endorsed.trust.to_string(),
            crate::db::hex(&hmac),
        ];
        private.extend([
            "SEEDER-PUBLIC-KEY".to_owned(),
            "ENDORSED-PUBLIC-KEY".to_owned(),
            "ISSUER-PUBLIC-KEY".to_owned(),
        ]);
        for value in private {
            assert!(
                !rendered.contains(value.as_str()),
                "private value leaked: {value} in {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn a_headless_plan_resolves_its_predecessor_and_unrecorded_additions() {
        let fixture = fixture().await;
        let v1_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            (
                "00000000-0000-4000-8000-000000000002",
                4,
                Tier::Endorsed,
                1.5,
                1,
            ),
            ("00000000-0000-4000-8000-000000000004", 2, Tier::New, 0.5, 1),
        ]);
        record_published_version(&fixture, 1, Some(&v1_facts), 10).await;

        // A clean headless restoration records the restored subject without a
        // family head row, so the predecessor is resolved from accepted
        // versions and its recorded closure still supplies the additions.
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let second = FamilyTargetId {
            family: fixture.family_id.clone(),
            version: TargetVersion::new(2).expect("v2"),
        };
        let previous = previous_release(&mut conn, &fixture.family_id, &second, None)
            .await
            .expect("previous")
            .expect("a headless second release still has a predecessor");
        assert_eq!(previous.version, 1);
        let closure = previous.images.expect("v1 recorded its image closure");
        assert_eq!(closure.len(), 3);
        assert!(closure.contains("00000000-0000-4000-8000-000000000001"));

        // A genuine first publication has no predecessor.
        let first = FamilyTargetId {
            family: fixture.family_id.clone(),
            version: TargetVersion::new(1).expect("v1"),
        };
        assert!(
            previous_release(&mut conn, &fixture.family_id, &first, None)
                .await
                .expect("previous")
                .is_none()
        );
        drop(conn);

        // Publishing the headless successor still gates against the candidate
        // itself and the real anchor, while additions use the resolved predecessor.
        let v2_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            ("00000000-0000-4000-8000-000000000003", 5, Tier::New, 1.0, 1),
        ]);
        publish(&fixture, 2, None, &v2_facts, 1, None, None, 20).await;
        let v2 = changelog(&fixture.pool, 2).await.expect("v2 changelog");
        assert!(
            v2.contains("Added since version 1"),
            "additions use the headless predecessor: {v2}"
        );
        assert!(
            v2.contains("vs anchor"),
            "the anchor comparison is reported: {v2}"
        );
        assert!(
            !v2.contains("vs previous"),
            "the self baseline is not labelled as the previous release: {v2}"
        );

        // A predecessor published before closures were recorded reports
        // additions as unavailable instead of claiming every image is new.
        let unrecorded = self::fixture().await;
        record_published_version(&unrecorded, 1, None, 10).await;
        let mut conn = unrecorded.pool.acquire().await.expect("connection");
        let second = FamilyTargetId {
            family: unrecorded.family_id.clone(),
            version: TargetVersion::new(2).expect("v2"),
        };
        let unknown = previous_release(&mut conn, &unrecorded.family_id, &second, None)
            .await
            .expect("previous")
            .expect("the predecessor version is still known");
        assert_eq!(unknown.version, 1);
        assert!(
            unknown.images.is_none(),
            "an unrecorded closure makes additions unavailable"
        );
        assert_eq!(
            summarize_release(&v1_facts, Some(&unknown)).added,
            None,
            "an unrecorded closure must not claim every image is new"
        );
    }

    #[tokio::test]
    async fn a_published_target_authors_a_truthful_changelog_and_preserves_previous_versions() {
        let fixture = fixture().await;
        let v1_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            (
                "00000000-0000-4000-8000-000000000002",
                4,
                Tier::Endorsed,
                1.5,
                1,
            ),
            ("00000000-0000-4000-8000-000000000004", 2, Tier::New, 0.5, 1),
        ]);
        publish(&fixture, 1, None, &v1_facts, 1, None, None, 10).await;

        let v1 = changelog(&fixture.pool, 1).await.expect("v1 changelog");
        assert_eq!(status(&fixture.pool, 1).await, "published");
        for image in [
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000004",
        ] {
            assert!(!v1.contains(image), "image id leaked: {v1}");
        }
        assert!(
            !v1.contains("credential") && !v1.contains("serial") && !v1.contains("hmac"),
            "private identifiers leaked: {v1}"
        );

        // The site reader exposes exactly the stored changelog.
        let site = crate::publish::site_data(&fixture.pool, &fixture.publish)
            .await
            .expect("site data");
        let page = look_page(&site);
        assert_eq!(page_version(page, "1.0.0").notes.changelog.join("\n"), v1);
        let v1_manifest = manifest(&fixture.pool, 1).await;

        // A later publication compares against the first release's recorded closure.
        let v2_facts = facts(&[
            (
                "00000000-0000-4000-8000-000000000001",
                7,
                Tier::Seeder,
                2.0,
                2,
            ),
            ("00000000-0000-4000-8000-000000000003", 5, Tier::New, 1.0, 1),
            ("00000000-0000-4000-8000-000000000004", 2, Tier::New, 0.5, 1),
        ]);
        let head = FamilyHead {
            target: FamilyTargetId {
                family: fixture.family_id.clone(),
                version: TargetVersion::new(1).expect("v1"),
            },
            source_limited: true,
            safety: CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            report: None,
            applicability: Applicability::Current,
        };
        publish(
            &fixture,
            2,
            Some(head),
            &v2_facts,
            1,
            Some(1),
            Some("Moderator note: re-anchored."),
            20,
        )
        .await;

        let v2 = changelog(&fixture.pool, 2).await.expect("v2 changelog");
        assert_eq!(status(&fixture.pool, 2).await, "published");
        assert!(
            v2.starts_with("Moderator note: re-anchored.\n"),
            "the moderator changelog is preserved: {v2}"
        );
        assert!(!v2.contains("00000000-0000-4000-8000-000000000003"));

        // The earlier version stays byte-for-byte unchanged.
        assert_eq!(
            changelog(&fixture.pool, 1).await.as_deref(),
            Some(v1.as_str())
        );
        assert_eq!(manifest(&fixture.pool, 1).await, v1_manifest);

        // A reserved version that never reaches publication publishes nothing.
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let pending = model_store::reserve_family_version(&mut conn, &fixture.family_id, 30)
            .await
            .expect("reserve");
        assert_eq!(pending.version.get(), 3);
        drop(conn);
        assert_eq!(status(&fixture.pool, 3).await, "provisional");
        assert!(changelog(&fixture.pool, 3).await.is_none());
        let site = crate::publish::site_data(&fixture.pool, &fixture.publish)
            .await
            .expect("site data");
        let page = look_page(&site);
        assert!(
            page.versions
                .iter()
                .all(|version| version.version().as_str() != "3.0.0"),
            "an unpublished reservation must not reach the site"
        );
    }

    async fn qualified_head_after(fixture: &Fixture, probes: Vec<StoredProbe>) -> FamilyHead {
        let facts = facts(&[(
            "00000000-0000-4000-8000-000000000001",
            7,
            Tier::Seeder,
            2.0,
            1,
        )]);
        publish(fixture, 1, None, &facts, 1, None, None, 10).await;
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let head = model_store::family_head(&mut conn, &fixture.family_id)
            .await
            .expect("head")
            .expect("v1 head");
        drop(conn);
        let mut release = release_record(2, 1);
        release.probes = probes;
        publish_as(
            fixture,
            2,
            Some(head),
            &facts,
            Some(1),
            None,
            20,
            PlanKind::Qualified,
            &release,
        )
        .await;
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let head = model_store::family_head(&mut conn, &fixture.family_id)
            .await
            .expect("head")
            .expect("v2 head");
        assert_eq!(head.target.version.get(), 2);
        head
    }

    #[tokio::test]
    async fn a_qualified_family_without_supported_probes_publishes_source_limited() {
        let fixture = fixture().await;
        let head = qualified_head_after(&fixture, Vec::new()).await;
        assert!(head.source_limited);
        assert!(head.report.is_none());
    }

    #[tokio::test]
    async fn a_qualified_family_with_a_supported_probe_is_not_source_limited() {
        let fixture = fixture().await;
        let probe = StoredProbe {
            id: looklab_model::probes::v1().probes[0].id.clone(),
            sigma: 0.5,
            sigma_post: 0.5,
            bias_de: 0.0,
            pre_clip_identified: true,
            support: TrustProbeSupport {
                sigma: true,
                density: true,
                clusters: true,
                bias: true,
                evidence: true,
            },
        };
        let head = qualified_head_after(&fixture, vec![probe]).await;
        assert!(!head.source_limited);
    }

    #[tokio::test]
    async fn a_gauge_reanchor_release_resets_the_anchor_and_logs_its_designation() {
        let fixture = fixture().await;
        sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES ('gauge_designation', ?, 5)")
            .bind(
                serde_json::json!({
                    "event": "gauge_designation",
                    "actor": "cli",
                    "body": BODY,
                    "exposure_mode": "dr100",
                    "wb_mode": "Custom",
                    "reason": "Custom WB is set from a neutral target",
                })
                .to_string(),
            )
            .execute(&fixture.pool)
            .await
            .expect("designation");
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let designation = admin::gauge_designations(&mut conn)
            .await
            .expect("designations")
            .pop()
            .expect("designation");
        drop(conn);
        let facts = facts(&[(
            "00000000-0000-4000-8000-000000000001",
            7,
            Tier::Seeder,
            2.0,
            1,
        )]);
        publish(&fixture, 1, None, &facts, 1, None, None, 10).await;
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let head = model_store::family_head(&mut conn, &fixture.family_id)
            .await
            .expect("head")
            .expect("v1 head");
        drop(conn);
        let mut release = release_record(2, 2);
        release.gauge_designation = Some(GaugeDesignationUse {
            designation: designation.id,
            reanchor: Some(GaugeReanchor {
                reference: designation.reference.clone(),
                previous_reference: None,
                previous_version: 1,
                delta_xi: 0.0,
            }),
        });
        publish_as(
            &fixture,
            2,
            Some(head),
            &facts,
            Some(1),
            None,
            20,
            PlanKind::Seed,
            &release,
        )
        .await;

        assert_eq!(status(&fixture.pool, 2).await, "published");
        assert_eq!(
            select_anchor(
                &fixture.pool,
                &fixture.family,
                TargetVersion::new(3).expect("version")
            )
            .await
            .expect("anchor"),
            Some(2)
        );
        let (payload,): (String,) = sqlx::query_as(
            "SELECT payload FROM audit_log WHERE type = 're_anchor' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&fixture.pool)
        .await
        .expect("re-anchor audit row");
        let payload: serde_json::Value = serde_json::from_str(&payload).expect("payload");
        assert_eq!(payload["look"], LOOK);
        assert_eq!(payload["version"], 2);
        assert_eq!(payload["actor"], "cli");
        assert_eq!(payload["reason"], designation.reason.as_str());
        assert_eq!(payload["gauge_designation"], designation.id.get());
    }
}

#[cfg(test)]
mod gauge_designation_tests {
    use super::*;
    use looklab_fit::synth::{MultiBodyConfig, multi_body};

    fn schema(white_balance_control: bool) -> looklab_schema::ControlSchema {
        let white_balance = if white_balance_control {
            "      - key: white_balance
        type: enum
        values: [auto, custom, daylight]
        default: auto
        look_affecting: true
        affects: [wb]
"
        } else {
            ""
        };
        looklab_schema::validate_control_schema(&format!(
            "body: fujifilm/x-t4
epochs:
  - id: 1
    firmware: {{ from: '1.00', to: '1.99' }}
    native_sims:
      - key: provia
        look: provia
        makernote: {{ tag: FilmMode, value: 0x0000 }}
    exposure_modes:
      - key: dr100
      - key: dr200
      - key: dr400
    controls:
      - key: dynamic_range
        type: enum
        values: [dr100, dr200, dr400]
        default: dr100
        look_affecting: true
        affects: [tone, exposure]
{white_balance}    solve_plan: []
"
        ))
        .expect("schema")
    }

    fn wb_key(key: &str) -> WbModeKey {
        WbModeKey::new(key).expect("wb key")
    }

    fn physical() -> BTreeSet<WbModeKey> {
        BTreeSet::from([wb_key("Custom"), wb_key("AutoAmbiancePriority")])
    }

    fn exposure_id(modes: &BodyModes, key: &str) -> ExposureModeId {
        modes
            .exposure
            .iter()
            .find_map(|(id, known)| (known.as_str() == key).then_some(*id))
            .expect("exposure mode")
    }

    fn wb_class_of(modes: &BodyModes, key: &str) -> WbModeClass {
        modes
            .wb
            .iter()
            .find_map(|(class, known)| (known.as_str() == key).then_some(*class))
            .expect("wb class")
    }

    fn designation(body: &UploadBodyId, wb: &str) -> admin::GaugeDesignation {
        serde_json::from_value(serde_json::json!({
            "id": 7,
            "actor": "cli",
            "reference": { "body": body, "exposure_mode": "dr100", "wb_mode": wb },
            "reason": "Custom WB is set from a neutral target",
            "designated_at": 0,
        }))
        .expect("designation")
    }

    fn reduced_options(gauges: Vec<ComponentGauge>) -> HierOptions {
        HierOptions {
            fit: FitOptions {
                max_samples_per_image: 150,
                hessian_samples: 800,
                max_sweeps: 3,
                sweep_budget: 200_000.0,
                ..FitOptions::default()
            },
            outer_iterations: 1,
            body_iterations: 2,
            gauges,
            ..HierOptions::default()
        }
    }

    /// Two synthetic bodies whose images use dr100 and the physical `Custom` WB mode.
    fn component(modes: &BodyModes) -> HierInput {
        let data = multi_body(&MultiBodyConfig {
            seed: 0x51e2_0031,
            bodies: 2,
            images_per_body: 2,
            samples_per_image: 150,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            ..MultiBodyConfig::default()
        });
        let mut input = data.body_data();
        for body in &mut input.bodies {
            body.default_mode = exposure_id(modes, "dr100");
            body.default_wb_mode = wb_class_of(modes, "Custom");
            for realization in &mut body.realizations {
                for image in &mut realization.images {
                    image.image.exposure_mode = exposure_id(modes, "dr100");
                    image.wb_mode = wb_class_of(modes, "Custom");
                }
            }
        }
        input
    }

    #[test]
    fn a_fresh_component_references_the_schema_default_exposure_mode_and_most_used_wb_mode() {
        let schema = schema(false);
        let modes = mode_maps(&[&schema.epochs[0]], &physical());
        let counts = BTreeMap::from([
            (wb_class_of(&modes, "AutoAmbiancePriority"), 3),
            (wb_class_of(&modes, "Custom"), 17),
        ]);
        assert_eq!(
            reference_modes(&schema, &modes, &counts),
            (exposure_id(&modes, "dr100"), wb_class_of(&modes, "Custom"))
        );
    }

    #[test]
    fn a_used_schema_default_wb_mode_is_the_fresh_reference() {
        let schema = schema(true);
        let modes = mode_maps(&[&schema.epochs[0]], &physical());
        let counts = BTreeMap::from([
            (wb_class_of(&modes, "auto"), 2),
            (wb_class_of(&modes, "Custom"), 17),
        ]);
        assert_eq!(
            reference_modes(&schema, &modes, &counts).1,
            wb_class_of(&modes, "auto")
        );
        let unused = BTreeMap::from([(wb_class_of(&modes, "Custom"), 17)]);
        assert_eq!(
            reference_modes(&schema, &modes, &unused).1,
            wb_class_of(&modes, "Custom")
        );
    }

    #[cfg(feature = "integration")]
    #[test]
    fn a_fresh_component_whose_largest_body_only_shot_dr200_pins_its_dr100() {
        let schema = schema(false);
        let modes = mode_maps(&[&schema.epochs[0]], &physical());
        let dr200 = exposure_id(&modes, "dr200");
        let mut input = component(&modes);
        let counts = BTreeMap::from([(wb_class_of(&modes, "Custom"), 3)]);
        let (default_mode, default_wb_mode) = reference_modes(&schema, &modes, &counts);
        for body in &mut input.bodies {
            body.default_mode = default_mode;
            body.default_wb_mode = default_wb_mode;
        }
        for realization in &mut input.bodies[0].realizations {
            for image in &mut realization.images {
                image.image.exposure_mode = dr200;
            }
        }
        let extra = input.bodies[0].realizations[0].images[0].clone();
        input.bodies[0].realizations[0].images.push(extra);
        let fit = fit_hierarchical(&input, &reduced_options(Vec::new())).expect("fit");
        let gauge = &fit.components[0];
        assert_eq!(gauge.designated.as_str(), input.bodies[0].id.as_str());
        assert_eq!(gauge.exposure_mode, exposure_id(&modes, "dr100"));
        assert_ne!(gauge.exposure_mode, dr200);
    }

    #[test]
    fn a_designation_pins_the_new_reference_in_a_cold_fit() {
        let schema = schema(false);
        let modes = mode_maps(&[&schema.epochs[0]], &physical());
        let input = component(&modes);
        let old = UploadBodyId::new(input.bodies[0].id.as_str()).expect("body");
        let new = UploadBodyId::new(input.bodies[1].id.as_str()).expect("body");
        let mut lineage = Lineage {
            gauge: Some(SavedGauge {
                inventory: modes.clone(),
                gauge: ComponentGauge {
                    designated: looklab_body::BodyId::new(old.as_str()).expect("body"),
                    exposure_mode: exposure_id(&modes, "dr100"),
                    wb_mode: wb_class_of(&modes, "Custom"),
                    anchored_delta: false,
                },
            }),
            ..Lineage::default()
        };
        let mut by_body =
            BTreeMap::from([(old.clone(), modes.clone()), (new.clone(), modes.clone())]);
        let designation = designation(&new, "Custom");

        let shift = pin_designation(&designation, &mut lineage, &input.bodies, &mut by_body)
            .expect("designation")
            .expect("designated body fits");

        assert_eq!(
            shift.previous_reference.map(|reference| reference.body),
            Some(old)
        );
        let options = hier_options(
            &WorkerConfig::new(PathBuf::from("db"), PathBuf::from("blobs")),
            &lineage,
            &input.bodies,
            None,
            BodyPin::Free,
        );
        let fit = fit_hierarchical(&input, &reduced_options(options.gauges)).expect("fit");
        let gauge = &fit.components[0];
        assert_eq!(gauge.designated.as_str(), new.as_str());
        assert_eq!(gauge_value(&fit.bodies, gauge), 0.0);
    }

    #[test]
    fn a_new_wb_schema_control_does_not_move_the_designated_reference() {
        let before = mode_maps(&[&schema(false).epochs[0]], &physical());
        let input = component(&before);
        let body = UploadBodyId::new(input.bodies[0].id.as_str()).expect("body");
        let designation = designation(&body, "Custom");
        let mut lineage = Lineage::default();
        let mut by_body = BTreeMap::from([(body.clone(), before.clone())]);
        pin_designation(&designation, &mut lineage, &input.bodies, &mut by_body)
            .expect("designation")
            .expect("designated body fits");

        let after = mode_maps(&[&schema(true).epochs[0]], &physical());
        let mut by_body = BTreeMap::from([(body.clone(), after.clone())]);
        rebind_lineage_modes(&mut lineage, &mut by_body).expect("rebind");
        let shift = pin_designation(&designation, &mut lineage, &input.bodies, &mut by_body)
            .expect("designation")
            .expect("designated body fits");

        assert_eq!(
            shift.previous_reference.as_ref(),
            Some(&designation.reference)
        );
        let saved = lineage.gauge.expect("gauge");
        assert_eq!(
            saved
                .inventory
                .wb
                .get(&saved.gauge.wb_mode)
                .map(WbModeKey::as_str),
            Some("Custom")
        );
        assert_ne!(saved.gauge.wb_mode, wb_class_of(&after, "custom"));
        assert_eq!(
            saved
                .inventory
                .exposure
                .get(&saved.gauge.exposure_mode)
                .map(ExposureModeKey::as_str),
            Some("dr100")
        );
    }

    #[test]
    fn an_unconverged_component_checkpoint_resumes_the_next_refit() {
        let modes = mode_maps(&[&schema(false).epochs[0]], &physical());
        let input = component(&modes);
        let mut options = reduced_options(Vec::new());
        let first = fit_hierarchical(&input, &options).expect("first refit");
        let saved = serde_json::to_string(&StoredCheckpoint {
            state: first.state.clone(),
            inventories: BTreeMap::new(),
        })
        .expect("checkpoint");
        let attempts = |states: [&str; 2]| -> BTreeMap<LookId, Option<model_store::FitAttempt>> {
            states
                .iter()
                .enumerate()
                .map(|(index, state)| {
                    (
                        LookId::new(format!("family-{index}").as_str()).expect("family"),
                        Some(model_store::FitAttempt {
                            states: BTreeMap::from([(
                                FAMILY_BLOCK.to_owned(),
                                model_store::FitCheckpoint::new(*state),
                            )]),
                            ..model_store::FitAttempt::default()
                        }),
                    )
                })
                .collect()
        };
        assert!(component_checkpoint(&attempts([&saved, "{}"])).is_none());
        let checkpoint = component_checkpoint(&attempts([&saved, &saved])).expect("agreed");

        options.resume = Some(checkpoint.state);
        let resumed =
            fit_with_checkpoint(&input, &mut options, fit_hierarchical).expect("resumed refit");
        assert_eq!(
            resumed.diagnostics.outer_iterations,
            first.diagnostics.outer_iterations + 1
        );
    }

    #[test]
    fn a_refit_after_publication_restarts_the_same_estimation() {
        let modes = mode_maps(&[&schema(false).epochs[0]], &physical());
        let mut input = component(&modes);
        let options = reduced_options(Vec::new());
        let target = input.families[0].target.clone();
        input.families[0] = free_family(target.clone(), None);
        let first =
            fit_with_checkpoint(&input, &mut options.clone(), fit_hierarchical).expect("first fit");

        let previous = previous_release();
        input.families[0] = free_family(target, Some(&previous.record));
        let refit =
            fit_with_checkpoint(&input, &mut options.clone(), fit_hierarchical).expect("refit");

        assert_ne!(first.families[0].look, previous.look);
        assert_eq!(first.families[0].look, refit.families[0].look);
        assert_eq!(
            first.state.families[0].lambdas,
            refit.state.families[0].lambdas
        );
        assert_eq!(first.diagnostics.evaluations, refit.diagnostics.evaluations);
    }

    fn previous_release() -> TargetSnapshot {
        let probes = looklab_model::probes::v1()
            .probes
            .into_iter()
            .map(|probe| StoredProbe {
                id: probe.id,
                sigma: 0.2,
                sigma_post: 0.2,
                bias_de: 0.0,
                pre_clip_identified: true,
                support: TrustProbeSupport {
                    sigma: true,
                    density: true,
                    clusters: true,
                    bias: true,
                    evidence: true,
                },
            })
            .collect();
        TargetSnapshot {
            look: Look::colorimetric(),
            record: ReleaseRecord {
                version: 4,
                gauge: 0.0,
                gauge_convention: GaugeConvention::Relative,
                anchor: 1,
                clip_k: 0.03,
                output_space: looklab_fit::RgbSpace::Srgb,
                probes,
                gated_since_anchor: GatedUnion::default(),
                converged: true,
                gate: None,
                approximation_p95: None,
                target: ReleaseTarget::Fitted,
                held_out_refit: HeldOutRefit::Unflagged,
                gauge_designation: None,
                provenance: ProvenanceSummary::default(),
                created_at: 0,
            },
            document: Vec::new(),
        }
    }

    /// The previous release's estimates and root observations on ten of its finite probes.
    fn reanchor_inputs() -> (TargetSnapshot, VersionProbes, Vec<RootObservation>) {
        let previous = previous_release();
        let candidate = stored_estimates(&previous.look, &previous.record, 0.0).expect("estimates");
        let roots = candidate
            .probes
            .iter()
            .filter(|probe| probe.post_clip.iter().all(|value| value.is_finite()))
            .take(10)
            .map(|probe| RootObservation {
                id: probe.id.clone(),
                jab: probe.post_clip,
            })
            .collect();
        (previous, candidate, roots)
    }

    fn shifted(candidate: &mut VersionProbes, roots: &[RootObservation], rooted: bool, by: f64) {
        for probe in &mut candidate.probes {
            if roots.iter().any(|root| root.id == probe.id) == rooted {
                probe.post_clip[1] += by;
                probe.pre_clip[1] += by;
            }
        }
    }

    #[test]
    fn a_reanchor_release_passes_when_only_unrooted_colour_moves() {
        let (previous, mut candidate, roots) = reanchor_inputs();
        shifted(&mut candidate, &roots, false, 3.0);
        let designation = designation(&UploadBodyId::new("fujifilm/x-t4").expect("body"), "Custom");
        let params = TrustParams::default();
        let (gate, published_gated, gauge) = reanchor_release(
            &params,
            &designation,
            None,
            &previous,
            &candidate,
            roots.clone(),
            0.0,
        )
        .expect("gate");
        assert!(gate.passed, "{:?}", gate.violations);
        assert_eq!(gate.kind, GateKind::ReAnchor);
        assert_eq!(published_gated, GatedUnion::at_anchor(&candidate));
        assert_eq!(gauge.designation, designation.id);
        assert_eq!(
            gauge.reanchor.map(|reanchor| reanchor.previous_version),
            Some(4)
        );
        let ordinary = gate_release(
            &params,
            &GateInput {
                candidate: candidate.clone(),
                previous: stored_estimates(&previous.look, &previous.record, 0.0)
                    .expect("estimates"),
                anchor: stored_estimates(&previous.look, &previous.record, 0.0).expect("estimates"),
                root_observations: roots,
                gated_since_anchor: GatedUnion::default(),
            },
        );
        assert!(!ordinary.passed);
    }

    #[test]
    fn a_reanchor_release_is_held_when_root_data_regresses() {
        let (previous, mut candidate, roots) = reanchor_inputs();
        shifted(&mut candidate, &roots, true, 3.5);
        let designation = designation(&UploadBodyId::new("fujifilm/x-t4").expect("body"), "Custom");
        let (gate, _, gauge) = reanchor_release(
            &TrustParams::default(),
            &designation,
            None,
            &previous,
            &candidate,
            roots,
            0.0,
        )
        .expect("gate");
        assert!(!gate.passed);
        let failure: serde_json::Value =
            serde_json::from_str(&gate_failure_json(&gate, Some(&gauge)).expect("failure"))
                .expect("json");
        assert_eq!(failure["kind"], "re_anchor");
        assert_eq!(failure["passed"], false);
        assert_eq!(failure["gauge_designation"]["designation"], 7);
        assert_eq!(
            failure["gauge_designation"]["reanchor"]["previous_version"],
            4
        );
    }
}
